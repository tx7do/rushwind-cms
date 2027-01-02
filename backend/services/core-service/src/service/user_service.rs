//! The user service — the complete user face (list/count/get plus the
//! write paths: create/update/delete with the credential row, the
//! password and existence checks), mirroring the reference's
//! user_service.go.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set, TransactionTrait};
use tonic::{Request, Response, Status};

use crate::data::user_repo;
use crate::service::context::{operator_of, operator_tenant_id};
use crate::state::{bad, db_status, not_found, ts_to_proto, AppState};
use store::entities::{
    sys_org_units, sys_positions, sys_roles, sys_tenants, sys_user_credentials, sys_user_org_units,
    sys_user_positions, sys_user_roles, sys_users,
};
use store::paging::fetch_paged;

use proto::proto::identity::service::v1 as identityv1;

/// Insert a USERNAME credential for a user (bcrypt of the given
/// password; no AES layer — administrative sets arrive in plaintext).
pub(crate) async fn insert_credential(
    db: &sea_orm::DatabaseTransaction,
    tenant_id: i64,
    user_id: i64,
    username: &str,
    password: &str,
) -> Result<(), Status> {
    let hashed = store::crypto::hash_password(password).map_err(Status::internal)?;
    sys_user_credentials::ActiveModel {
        tenant_id: Set(Some(tenant_id)),
        user_id: Set(Some(user_id)),
        identity_type: Set(Some("USERNAME".to_string())),
        identifier: Set(Some(username.to_string())),
        credential_type: Set(Some("PASSWORD_HASH".to_string())),
        credential: Set(Some(hashed)),
        is_primary: Set(Some(true)),
        status: Set(Some("ENABLED".to_string())),
        created_at: Set(Some(store::now())),
        ..Default::default()
    }
    .insert(db)
    .await
    .map_err(db_status)?;
    Ok(())
}

/// The reference's constants.DefaultAdminUserName.
const DEFAULT_ADMIN_USER_NAME: &str = "admin";

/// 关联 id 收集：单值并入复数集（>0 才收、重复去重）——参照的
/// CreateWithTx/Update 收集语义。
fn merge_relation_ids(plural: &[i64], singular: Option<i64>) -> Vec<i64> {
    let mut ids = Vec::new();
    for id in plural.iter().copied().chain(singular) {
        if id > 0 && !ids.contains(&id) {
            ids.push(id);
        }
    }
    ids
}

/// 组织单元绑定（create/update 共用，delete-then-insert 整组重建）。
/// 空列表 = 本次不动绑定（参照 AssignUserOrgUnits 的空集早退）；非空 =
/// 清后全量重建，行全部 ACTIVE / is_primary / assigned_at=start_at=now。
async fn sync_org_units(
    db: &sea_orm::DatabaseTransaction,
    tenant_id: i64,
    user_id: i64,
    org_unit_ids: &[i64],
) -> Result<(), Status> {
    let unique: Vec<i64> = org_unit_ids
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if unique.is_empty() {
        return Ok(());
    }
    sys_user_org_units::Entity::delete_many()
        .filter(
            sea_orm::Condition::all()
                .add(sys_user_org_units::Column::TenantId.eq(tenant_id))
                .add(sys_user_org_units::Column::UserId.eq(user_id)),
        )
        .exec(db)
        .await
        .map_err(db_status)?;
    let now = store::now();
    for org_unit_id in &unique {
        sys_user_org_units::ActiveModel {
            tenant_id: Set(Some(tenant_id)),
            user_id: Set(user_id),
            org_unit_id: Set(*org_unit_id),
            is_primary: Set(true),
            status: Set(Some("ACTIVE".to_string())),
            assigned_at: Set(Some(now)),
            start_at: Set(Some(now)),
            created_at: Set(Some(now)),
            ..Default::default()
        }
        .insert(db)
        .await
        .map_err(db_status)?;
    }
    Ok(())
}

/// 岗位绑定（组织单元同款 delete-then-insert 语义）。
async fn sync_positions(
    db: &sea_orm::DatabaseTransaction,
    tenant_id: i64,
    user_id: i64,
    position_ids: &[i64],
) -> Result<(), Status> {
    let unique: Vec<i64> = position_ids
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    if unique.is_empty() {
        return Ok(());
    }
    sys_user_positions::Entity::delete_many()
        .filter(
            sea_orm::Condition::all()
                .add(sys_user_positions::Column::TenantId.eq(tenant_id))
                .add(sys_user_positions::Column::UserId.eq(user_id)),
        )
        .exec(db)
        .await
        .map_err(db_status)?;
    let now = store::now();
    for position_id in &unique {
        sys_user_positions::ActiveModel {
            tenant_id: Set(Some(tenant_id)),
            user_id: Set(user_id),
            position_id: Set(*position_id),
            is_primary: Set(Some(true)),
            status: Set("ACTIVE".to_string()),
            assigned_at: Set(Some(now)),
            start_at: Set(Some(now)),
            created_at: Set(Some(now)),
            ..Default::default()
        }
        .insert(db)
        .await
        .map_err(db_status)?;
    }
    Ok(())
}

/// 用户视图装配：绑定 id 集（角色/组织/岗位）按用户批量加载，名称与
/// 编码按去重后的 id 集各一把查回——list/get 共用（对位参照的
/// enrichRelations 聚合面；绑定 id 引用已删行时名字静默缺席）。
pub(crate) async fn user_views(
    db: &sea_orm::DatabaseConnection,
    rows: Vec<sys_users::Model>,
) -> Result<Vec<identityv1::User>, Status> {
    let user_ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
    let mut role_of: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    let mut org_of: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    let mut pos_of: BTreeMap<i64, Vec<i64>> = BTreeMap::new();
    if !user_ids.is_empty() {
        for r in sys_user_roles::Entity::find()
            .filter(sys_user_roles::Column::UserId.is_in(&user_ids))
            .all(db)
            .await
            .map_err(db_status)?
        {
            role_of.entry(r.user_id).or_default().push(r.role_id);
        }
        for r in sys_user_org_units::Entity::find()
            .filter(sys_user_org_units::Column::UserId.is_in(&user_ids))
            .all(db)
            .await
            .map_err(db_status)?
        {
            org_of.entry(r.user_id).or_default().push(r.org_unit_id);
        }
        for r in sys_user_positions::Entity::find()
            .filter(sys_user_positions::Column::UserId.is_in(&user_ids))
            .all(db)
            .await
            .map_err(db_status)?
        {
            pos_of.entry(r.user_id).or_default().push(r.position_id);
        }
    }

    let role_ids: BTreeSet<i64> = role_of.values().flatten().copied().collect();
    let roles: HashMap<i64, (Option<String>, Option<String>)> = if role_ids.is_empty() {
        HashMap::new()
    } else {
        sys_roles::Entity::find()
            .filter(sys_roles::Column::Id.is_in(role_ids))
            .all(db)
            .await
            .map_err(db_status)?
            .into_iter()
            .map(|r| (r.id, (r.name.clone(), r.code)))
            .collect()
    };
    let org_ids: BTreeSet<i64> = org_of.values().flatten().copied().collect();
    let orgs: HashMap<i64, String> = if org_ids.is_empty() {
        HashMap::new()
    } else {
        sys_org_units::Entity::find()
            .filter(sys_org_units::Column::Id.is_in(org_ids))
            .all(db)
            .await
            .map_err(db_status)?
            .into_iter()
            .map(|r| (r.id, r.name))
            .collect()
    };
    let pos_ids: BTreeSet<i64> = pos_of.values().flatten().copied().collect();
    let positions: HashMap<i64, String> = if pos_ids.is_empty() {
        HashMap::new()
    } else {
        sys_positions::Entity::find()
            .filter(sys_positions::Column::Id.is_in(pos_ids))
            .all(db)
            .await
            .map_err(db_status)?
            .into_iter()
            .map(|r| (r.id, r.name))
            .collect()
    };
    let tenant_ids: BTreeSet<i64> = rows.iter().filter_map(|r| r.tenant_id).collect();
    let tenants: HashMap<i64, String> = if tenant_ids.is_empty() {
        HashMap::new()
    } else {
        sys_tenants::Entity::find()
            .filter(sys_tenants::Column::Id.is_in(tenant_ids))
            .all(db)
            .await
            .map_err(db_status)?
            .into_iter()
            .filter_map(|t| t.name.map(|n| (t.id, n)))
            .collect()
    };

    Ok(rows
        .into_iter()
        .map(|row| {
            let mut u = user_proto(row.clone());
            let role_ids = role_of.remove(&row.id).unwrap_or_default();
            u.role_ids = role_ids.to_vec();
            u.roles = role_ids
                .iter()
                .filter_map(|id| roles.get(id).and_then(|(_, code)| code.clone()))
                .collect();
            u.role_names = role_ids
                .iter()
                .filter_map(|id| roles.get(id).and_then(|(name, _)| name.clone()))
                .collect();
            let org_unit_ids = org_of.remove(&row.id).unwrap_or_default();
            u.org_unit_ids = org_unit_ids.to_vec();
            u.org_unit_names = org_unit_ids
                .iter()
                .filter_map(|id| orgs.get(id).cloned())
                .collect();
            let position_ids = pos_of.remove(&row.id).unwrap_or_default();
            u.position_ids = position_ids.to_vec();
            u.position_names = position_ids
                .iter()
                .filter_map(|id| positions.get(id).cloned())
                .collect();
            u.tenant_name = row.tenant_id.and_then(|tid| tenants.get(&tid).cloned());
            u
        })
        .collect())
}

pub(crate) fn user_proto(r: sys_users::Model) -> identityv1::User {
    identityv1::User {
        id: Some(r.id),
        tenant_id: r.tenant_id,
        username: r.username,
        nickname: r.nickname,
        realname: r.realname,
        email: r.email,
        mobile: r.mobile,
        telephone: r.telephone,
        avatar: r.avatar,
        address: r.address,
        region: r.region,
        description: r.description,
        gender: r.gender.as_deref().map(|_| 1),
        last_login_at: r.last_login_at.and_then(ts_to_proto),
        last_login_ip: r.last_login_ip,
        status: Some(1),
        created_at: r.created_at.and_then(ts_to_proto),
        updated_at: r.updated_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

// ── User writes ──────────────────────────────────────────────────────

pub struct UserService {
    pub state: Arc<AppState>,
}

#[async_trait::async_trait]
impl identityv1::user_service_server::UserService for UserService {
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<identityv1::ListUserResponse>, Status> {
        let (rows, total) = fetch_paged(
            &self.state.db,
            sys_users::Entity::find(),
            &request.into_inner(),
        )
        .await
        .map_err(|e| Status::internal(e.message))?;
        let items = user_views(&self.state.db, rows).await?;
        Ok(Response::new(identityv1::ListUserResponse {
            items,
            total: total as i64,
        }))
    }

    async fn count(
        &self,
        _request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<identityv1::CountUserResponse>, Status> {
        use sea_orm::PaginatorTrait as _;
        let total = sys_users::Entity::find()
            .count(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(identityv1::CountUserResponse {
            count: total as i64,
        }))
    }

    async fn get(
        &self,
        request: Request<identityv1::GetUserRequest>,
    ) -> Result<Response<identityv1::User>, Status> {
        let req = request.into_inner();
        let Some(identityv1::get_user_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        let row = user_repo::users_by_id(&self.state.db, id).await?;
        let mut views = user_views(&self.state.db, vec![row]).await?;
        let view = views.pop().ok_or_else(|| not_found("user"))?;
        Ok(Response::new(view))
    }

    async fn create(
        &self,
        request: Request<identityv1::CreateUserRequest>,
    ) -> Result<Response<identityv1::User>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        let password = req.password.unwrap_or_else(|| "12345678".to_string());
        let txn = self.state.db.begin().await.map_err(db_status)?;
        let row = sys_users::ActiveModel {
            tenant_id: Set(data.tenant_id),
            username: Set(Some(data.username.clone().unwrap_or_default())),
            nickname: Set(data.nickname),
            realname: Set(data.realname),
            email: Set(data.email),
            mobile: Set(data.mobile),
            avatar: Set(data.avatar),
            status: Set(Some("NORMAL".to_string())),
            created_at: Set(Some(store::now())),
            updated_at: Set(Some(store::now())),
            ..Default::default()
        }
        .insert(&txn)
        .await
        .map_err(db_status)?;
        insert_credential(
            &txn,
            row.tenant_id.unwrap_or(0),
            row.id,
            &row.username.clone().unwrap_or_default(),
            &password,
        )
        .await?;
        // Role bindings (default: the tenant:user role, so created
        // users can actually sign in).
        let role_ids: Vec<i64> = if data.role_ids.is_empty() {
            sys_roles::Entity::find()
                .filter(
                    sea_orm::Condition::all()
                        .add(sys_roles::Column::TenantId.eq(row.tenant_id.unwrap_or(0)))
                        .add(sys_roles::Column::Code.eq("tenant:user")),
                )
                .one(&txn)
                .await
                .map_err(db_status)?
                .map(|r| vec![r.id])
                .unwrap_or_default()
        } else {
            data.role_ids.clone()
        };
        for role_id in role_ids {
            sys_user_roles::ActiveModel {
                tenant_id: Set(row.tenant_id),
                user_id: Set(row.id),
                role_id: Set(role_id),
                is_primary: Set(true),
                status: Set("ACTIVE".to_string()),
                created_at: Set(Some(store::now())),
                ..Default::default()
            }
            .insert(&txn)
            .await
            .map_err(db_status)?;
        }
        // 组织/岗位绑定（参照 CreateWithTx：单值并入复数集，>0 才收；
        // 空集 = 无行，非空 = 逐条 ACTIVE 绑定）。
        let org_unit_ids = merge_relation_ids(&data.org_unit_ids, data.org_unit_id);
        let position_ids = merge_relation_ids(&data.position_ids, data.position_id);
        for org_unit_id in org_unit_ids {
            sys_user_org_units::ActiveModel {
                tenant_id: Set(row.tenant_id),
                user_id: Set(row.id),
                org_unit_id: Set(org_unit_id),
                is_primary: Set(true),
                status: Set(Some("ACTIVE".to_string())),
                assigned_at: Set(Some(store::now())),
                start_at: Set(Some(store::now())),
                created_at: Set(Some(store::now())),
                ..Default::default()
            }
            .insert(&txn)
            .await
            .map_err(db_status)?;
        }
        for position_id in position_ids {
            sys_user_positions::ActiveModel {
                tenant_id: Set(row.tenant_id),
                user_id: Set(row.id),
                position_id: Set(position_id),
                is_primary: Set(Some(true)),
                status: Set("ACTIVE".to_string()),
                assigned_at: Set(Some(store::now())),
                start_at: Set(Some(store::now())),
                created_at: Set(Some(store::now())),
                ..Default::default()
            }
            .insert(&txn)
            .await
            .map_err(db_status)?;
        }
        txn.commit().await.map_err(db_status)?;
        let mut views = user_views(&self.state.db, vec![row]).await?;
        let view = views.pop().ok_or_else(|| not_found("user"))?;
        Ok(Response::new(view))
    }

    async fn update(
        &self,
        request: Request<identityv1::UpdateUserRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let data = req.data;
        let row = sys_users::Entity::find_by_id(req.id)
            .one(&self.state.db)
            .await
            .map_err(db_status)?
            .ok_or_else(|| not_found("user"))?;
        let mut a: sys_users::ActiveModel = row.into();
        if let Some(data) = &data {
            if let Some(v) = data.nickname.clone() {
                a.nickname = Set(Some(v));
            }
            if let Some(v) = data.realname.clone() {
                a.realname = Set(Some(v));
            }
            if let Some(v) = data.email.clone() {
                a.email = Set(Some(v));
            }
            if let Some(v) = data.mobile.clone() {
                a.mobile = Set(Some(v));
            }
            if let Some(v) = data.avatar.clone() {
                a.avatar = Set(Some(v));
            }
            if let Some(v) = data.status {
                a.status = Set(Some(if v == 1 { "NORMAL" } else { "DISABLED" }.to_string()));
            }
        }
        a.updated_at = Set(Some(store::now()));
        let row = a.update(&self.state.db).await.map_err(db_status)?;
        if let Some(password) = req.password.filter(|p| !p.is_empty()) {
            let cred = sys_user_credentials::Entity::find()
                .filter(
                    sea_orm::Condition::all()
                        .add(sys_user_credentials::Column::UserId.eq(row.id))
                        .add(sys_user_credentials::Column::IdentityType.eq("USERNAME")),
                )
                .one(&self.state.db)
                .await
                .map_err(db_status)?
                .ok_or_else(|| not_found("credential"))?;
            let hashed = store::crypto::hash_password(&password).map_err(Status::internal)?;
            let mut ca: sys_user_credentials::ActiveModel = cred.into();
            ca.credential = Set(Some(hashed));
            ca.updated_at = Set(Some(store::now()));
            ca.update(&self.state.db).await.map_err(db_status)?;
        }
        // 组织/岗位绑定重建（参照 Update：载荷即全量提交语义；空集 =
        // 本次不动，非空 = 清后重建——单事务原子落库）。
        if let Some(data) = &data {
            let org_unit_ids = merge_relation_ids(&data.org_unit_ids, data.org_unit_id);
            let position_ids = merge_relation_ids(&data.position_ids, data.position_id);
            if !org_unit_ids.is_empty() || !position_ids.is_empty() {
                let tenant_id = row.tenant_id.unwrap_or(0);
                let txn = self.state.db.begin().await.map_err(db_status)?;
                sync_org_units(&txn, tenant_id, row.id, &org_unit_ids).await?;
                sync_positions(&txn, tenant_id, row.id, &position_ids).await?;
                txn.commit().await.map_err(db_status)?;
            }
        }
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn delete(
        &self,
        request: Request<identityv1::DeleteUserRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        // The operator context is mandatory: an anonymous delete must
        // never pass (the reference errors before any lookup).
        let operator_id = operator_of(&request)?;
        let caller_tenant_id = operator_tenant_id(&request);
        let req = request.into_inner();
        let Some(identityv1::delete_user_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        let txn = self.state.db.begin().await.map_err(db_status)?;
        let target = sys_users::Entity::find_by_id(id)
            .one(&txn)
            .await
            .map_err(db_status)?
            .ok_or_else(|| not_found("user"))?;
        // Tenant scope: the reference's viewer-predicated lookup hides
        // cross-tenant users from tenant operators.
        if caller_tenant_id > 0 && target.tenant_id.unwrap_or(0) != caller_tenant_id {
            return Err(not_found("user"));
        }

        // 禁止删除默认超级管理员：初始化时创建的平台级 admin（恒为 id=1，
        // 即便后续改名也由 id 兜底保护）。
        if target.id == 1
            || (target.username.as_deref() == Some(DEFAULT_ADMIN_USER_NAME)
                && target.tenant_id.unwrap_or(0) == 0)
        {
            return Err(bad("default admin cannot be deleted"));
        }
        // 禁止删除自己：误删自身账号将导致当前会话立即失去管理能力。
        if target.id == operator_id {
            return Err(bad("cannot delete yourself"));
        }

        // The reference cascades via its ent edges inside one tx; here
        // the relation rows go explicitly, same transaction.
        sys_users::Entity::delete_by_id(id)
            .exec(&txn)
            .await
            .map_err(db_status)?;
        sys_user_credentials::Entity::delete_many()
            .filter(sys_user_credentials::Column::UserId.eq(id))
            .exec(&txn)
            .await
            .map_err(db_status)?;
        sys_user_roles::Entity::delete_many()
            .filter(sys_user_roles::Column::UserId.eq(id))
            .exec(&txn)
            .await
            .map_err(db_status)?;
        // 组织/岗位绑定随行清除（参照 removeUserRelations 三面全清）。
        sys_user_org_units::Entity::delete_many()
            .filter(sys_user_org_units::Column::UserId.eq(id))
            .exec(&txn)
            .await
            .map_err(db_status)?;
        sys_user_positions::Entity::delete_many()
            .filter(sys_user_positions::Column::UserId.eq(id))
            .exec(&txn)
            .await
            .map_err(db_status)?;
        txn.commit().await.map_err(db_status)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn user_exists(
        &self,
        request: Request<identityv1::UserExistsRequest>,
    ) -> Result<Response<identityv1::UserExistsResponse>, Status> {
        let req = request.into_inner();
        let row = match req.query_by {
            Some(identityv1::user_exists_request::QueryBy::Id(id)) => {
                sys_users::Entity::find_by_id(id).one(&self.state.db).await
            }
            Some(identityv1::user_exists_request::QueryBy::Username(username)) => {
                sys_users::Entity::find()
                    .filter(sys_users::Column::Username.eq(username))
                    .one(&self.state.db)
                    .await
            }
            _ => return Err(bad("query_by required")),
        }
        .map_err(db_status)?;
        Ok(Response::new(identityv1::UserExistsResponse {
            exist: row.is_some(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use identityv1::delete_user_request::QueryBy as DeleteBy;
    use identityv1::get_user_request::QueryBy as GetBy;
    use identityv1::user_exists_request::QueryBy as ExistsBy;
    use identityv1::user_service_server::UserService as _;
    use identityv1::{
        CreateUserRequest, DeleteUserRequest, GetUserRequest, UpdateUserRequest, UserExistsRequest,
    };
    use proto::proto::pagination::PagingRequest;

    // ── the fixtures ──────────────────────────────────────────────────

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
            tenant_id: Some(2),
            username: Some(format!("user{id}")),
            nickname: Some("昵称".into()),
            realname: None,
            email: None,
            mobile: None,
            telephone: None,
            avatar: None,
            address: None,
            region: None,
            description: None,
            gender: Some("MALE".into()),
            last_login_at: None,
            last_login_ip: None,
            locked_until: None,
            status: Some("NORMAL".into()),
        }
    }

    fn role(id: i64, code: &str, name: &str) -> sys_roles::Model {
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
            tenant_id: Some(2),
            status: "ON".into(),
            name: Some(name.into()),
            code: Some(code.into()),
            is_protected: false,
            r#type: "SYSTEM".into(),
            parent_id: None,
        }
    }

    fn org_unit(id: i64, name: &str) -> sys_org_units::Model {
        sys_org_units::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            status: "ON".into(),
            sort_order: None,
            tenant_id: Some(2),
            remark: None,
            description: None,
            path: Some(format!("/{id}/")),
            name: name.into(),
            code: None,
            leader_id: None,
            r#type: "DEPARTMENT".into(),
            business_scopes: None,
            external_id: None,
            is_legal_entity: None,
            registration_number: None,
            tax_id: None,
            legal_entity_org_id: None,
            address: None,
            phone: None,
            email: None,
            timezone: None,
            country: None,
            latitude: None,
            longitude: None,
            start_at: None,
            end_at: None,
            contact_user_id: None,
            permission_tags: None,
            parent_id: None,
        }
    }

    fn position(id: i64, name: &str) -> sys_positions::Model {
        sys_positions::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            sort_order: None,
            remark: None,
            tenant_id: Some(2),
            status: "ON".into(),
            name: name.into(),
            code: format!("pos-{id}"),
            org_unit_id: 21,
            reports_to_position_id: None,
            description: None,
            job_family: None,
            job_grade: None,
            level: None,
            headcount: 0,
            is_key_position: false,
            r#type: "REGULAR".into(),
            start_at: None,
            end_at: None,
        }
    }

    fn tenant(id: i64, name: &str) -> sys_tenants::Model {
        sys_tenants::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            remark: None,
            name: Some(name.into()),
            code: Some(format!("t{id}")),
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

    fn user_role(id: i64, user_id: i64, role_id: i64) -> sys_user_roles::Model {
        sys_user_roles::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            tenant_id: Some(2),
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

    fn user_org_unit(id: i64, user_id: i64, org_unit_id: i64) -> sys_user_org_units::Model {
        sys_user_org_units::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            tenant_id: Some(2),
            remark: None,
            user_id,
            org_unit_id,
            position_id: None,
            start_at: None,
            end_at: None,
            assigned_at: None,
            assigned_by: None,
            is_primary: true,
            status: Some("ACTIVE".into()),
        }
    }

    fn user_position(id: i64, user_id: i64, position_id: i64) -> sys_user_positions::Model {
        sys_user_positions::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            tenant_id: Some(2),
            remark: None,
            user_id,
            position_id,
            is_primary: Some(true),
            start_at: None,
            end_at: None,
            assigned_at: None,
            assigned_by: None,
            status: "ACTIVE".into(),
        }
    }

    fn credential(id: i64, user_id: i64) -> sys_user_credentials::Model {
        sys_user_credentials::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            tenant_id: Some(2),
            user_id: Some(user_id),
            identity_type: Some("USERNAME".into()),
            identifier: Some("x".into()),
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

    fn svc_of(state: &Arc<AppState>) -> UserService {
        UserService {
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

    // ── the private helpers ───────────────────────────────────────────

    #[test]
    fn merge_relation_ids_joins_the_singular_id_when_positive_and_new() {
        assert_eq!(merge_relation_ids(&[2, 1], Some(3)), [2, 1, 3]);
        assert_eq!(merge_relation_ids(&[2, 1], Some(1)), [2, 1]);
        assert_eq!(merge_relation_ids(&[2, 1], Some(0)), [2, 1]);
        assert_eq!(merge_relation_ids(&[2, 1], Some(-5)), [2, 1]);
        assert_eq!(merge_relation_ids(&[2, 1], None), [2, 1]);
        assert_eq!(merge_relation_ids(&[], Some(3)), [3]);
    }

    #[test]
    fn user_proto_maps_the_columns_and_reads_any_gender_as_male() {
        let p = user_proto(user(7));
        assert_eq!(p.id, Some(7));
        assert_eq!(p.tenant_id, Some(2));
        assert_eq!(p.username.as_deref(), Some("user7"));
        assert_eq!(p.nickname.as_deref(), Some("昵称"));
        assert_eq!(p.gender, Some(1));
        // The view reads as NORMAL whatever the column carries.
        assert_eq!(p.status, Some(1));
        assert!(p.created_at.is_none());
        assert!(p.last_login_at.is_none());
        assert_eq!(
            user_proto(sys_users::Model {
                gender: None,
                ..user(7)
            })
            .gender,
            None
        );
    }

    #[tokio::test]
    async fn sync_helpers_leave_the_bindings_alone_on_an_empty_set() {
        let state = Script::new().state();
        let txn = state.db.begin().await.unwrap();
        sync_org_units(&txn, 2, 7, &[]).await.unwrap();
        sync_positions(&txn, 2, 7, &[]).await.unwrap();
        assert!(sql_log(&state.db).is_empty(), "no statement ran");
    }

    // ── list / count ──────────────────────────────────────────────────

    #[tokio::test]
    async fn list_assembles_the_relation_views() {
        // The first user carries a role, an org unit, a position and a
        // tenant; the second has nothing bound and no tenant.
        let state = Script::new()
            .q([count_row(2)])
            .q([
                user(7),
                sys_users::Model {
                    tenant_id: None,
                    ..user(8)
                },
            ])
            .q([user_role(1, 7, 11)])
            .q([user_org_unit(1, 7, 21)])
            .q([user_position(1, 7, 31)])
            .q([role(11, "editor", "编辑")])
            .q([org_unit(21, "研发部")])
            .q([position(31, "工程师")])
            .q([tenant(2, "ACME")])
            .state();
        let resp = svc_of(&state)
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.total, 2);
        let (first, second) = (&resp.items[0], &resp.items[1]);
        assert_eq!(first.id, Some(7));
        assert_eq!(first.username.as_deref(), Some("user7"));
        assert_eq!(first.gender, Some(1));
        assert_eq!(first.status, Some(1));
        assert_eq!(first.role_ids, [11]);
        assert_eq!(first.roles, ["editor"]);
        assert_eq!(first.role_names, ["编辑"]);
        assert_eq!(first.org_unit_ids, [21]);
        assert_eq!(first.org_unit_names, ["研发部"]);
        assert_eq!(first.position_ids, [31]);
        assert_eq!(first.position_names, ["工程师"]);
        assert_eq!(first.tenant_name.as_deref(), Some("ACME"));
        assert!(second.role_ids.is_empty());
        assert!(second.org_unit_names.is_empty());
        assert!(second.position_names.is_empty());
        assert_eq!(second.tenant_name, None);
        assert_eq!(second.gender, Some(1));
        // count, page, the three binding batches, then the four name lookups.
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 9);
        for (i, table) in [
            (2, "\"sys_user_roles\""),
            (3, "\"sys_user_org_units\""),
            (4, "\"sys_user_positions\""),
            (5, "\"sys_roles\""),
            (6, "\"sys_org_units\""),
            (7, "\"sys_positions\""),
            (8, "\"sys_tenants\""),
        ] {
            assert!(log[i].contains(table), "{}", log[i]);
        }

        // A binding that points at a deleted role keeps the id and loses
        // the name; a nameless tenant reads as no tenant.
        let state = Script::new()
            .q([count_row(1)])
            .q([sys_users::Model {
                tenant_id: None,
                ..user(7)
            }])
            .q([user_role(1, 7, 99)])
            .none()
            .none()
            .none()
            .state();
        let resp = svc_of(&state)
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.items[0].role_ids, [99]);
        assert!(resp.items[0].roles.is_empty());
        assert!(resp.items[0].role_names.is_empty());
        assert_eq!(resp.items[0].tenant_name, None);

        // no_paging skips the count: the total is the page length.
        let state = Script::new()
            .q([user(7)])
            .none()
            .none()
            .none()
            .q([tenant(2, "ACME")])
            .state();
        let resp = svc_of(&state)
            .list(Request::new(PagingRequest {
                no_paging: Some(true),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.total, 1);
        assert_eq!(sql_log(&state.db).len(), 5);

        // An empty page never queries the relations.
        let state = Script::new()
            .q([count_row(0)])
            .q(Vec::<sys_users::Model>::new())
            .state();
        let resp = svc_of(&state)
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert!(resp.items.is_empty());
        assert_eq!(sql_log(&state.db).len(), 2);

        // The page failing, or a binding batch failing, answers Internal.
        let svc = svc_of(&Script::new().q([count_row(1)]).q_err(db_err()).state());
        let err = svc
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
        let svc = svc_of(
            &Script::new()
                .q([count_row(1)])
                .q([user(7)])
                .q_err(db_err())
                .state(),
        );
        let err = svc
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn count_reads_the_aggregate() {
        let svc = svc_of(&Script::new().q([count_row(7)]).state());
        let resp = svc
            .count(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.count, 7);
        let err = svc_of(&Script::new().q_err(db_err()).state())
            .count(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    // ── get ───────────────────────────────────────────────────────────

    #[tokio::test]
    async fn get_resolves_by_id_and_assembles_the_view() {
        let req = |q: Option<GetBy>| {
            Request::new(GetUserRequest {
                query_by: q,
                ..Default::default()
            })
        };
        let state = Script::new()
            .q([user(7)])
            .none()
            .none()
            .none()
            .q([tenant(2, "ACME")])
            .state();
        let got = svc_of(&state)
            .get(req(Some(GetBy::Id(7))))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(7));
        assert_eq!(got.tenant_name.as_deref(), Some("ACME"));
        // Only the id discriminator is honoured.
        let err = svc_of(&state_bare()).get(req(None)).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required")
        );
        let err = svc_of(&state_bare())
            .get(req(Some(GetBy::Username("user7".into()))))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "query_by required");
        // A miss is not found; a failing lookup answers Internal.
        let err = svc_of(&Script::new().none().state())
            .get(req(Some(GetBy::Id(9))))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "users not found")
        );
        let err = svc_of(&state_bare())
            .get(req(Some(GetBy::Id(7))))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    // ── create ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn create_writes_the_user_the_credential_and_the_bindings() {
        let svc = svc_of(&state_bare());
        let err = svc
            .create(Request::new(CreateUserRequest {
                data: None,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        // Explicit roles and the merged org/position sets: the singular
        // ids join the plural sets (deduplicated, positive only).
        let state = Script::new()
            .q([user(9)])
            .q([credential(1, 9)])
            .q([user_role(1, 9, 11)])
            .q([user_org_unit(1, 9, 21)])
            .q([user_org_unit(2, 9, 22)])
            .q([user_position(1, 9, 31)])
            .q([user_role(1, 9, 11)])
            .q([user_org_unit(1, 9, 21), user_org_unit(2, 9, 22)])
            .q([user_position(1, 9, 31)])
            .q([role(11, "editor", "编辑")])
            .q([org_unit(21, "研发部")])
            .q([position(31, "工程师")])
            .q([tenant(2, "ACME")])
            .state();
        let svc = svc_of(&state);
        let created = svc
            .create(Request::new(CreateUserRequest {
                data: Some(identityv1::User {
                    tenant_id: Some(2),
                    username: Some("alice".into()),
                    role_ids: vec![11],
                    org_unit_ids: vec![21, 21],
                    org_unit_id: Some(22),
                    position_id: Some(31),
                    ..Default::default()
                }),
                password: Some("s3cret".into()),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(created.id, Some(9));
        assert_eq!(created.username.as_deref(), Some("user9"));
        assert_eq!(created.role_ids, [11]);
        assert_eq!(created.org_unit_ids, [21, 22]);
        assert_eq!(created.position_ids, [31]);
        // One transaction: the user, the credential, then each binding;
        // the view assembles after the commit.
        let stmts = statements(&state.db);
        assert_eq!(stmts.len(), 15);
        assert_eq!(stmts[0].0, "BEGIN");
        for i in [1, 2, 3, 4, 5, 6] {
            assert!(stmts[i].0.starts_with("INSERT INTO"), "{}", stmts[i].0);
        }
        assert!(stmts[1].0.contains("\"sys_users\""), "{}", stmts[1].0);
        assert!(
            stmts[2].0.contains("\"sys_user_credentials\""),
            "{}",
            stmts[2].0
        );
        assert!(stmts[3].0.contains("\"sys_user_roles\""), "{}", stmts[3].0);
        assert!(
            stmts[4].0.contains("\"sys_user_org_units\""),
            "{}",
            stmts[4].0
        );
        assert!(
            stmts[5].0.contains("\"sys_user_org_units\""),
            "{}",
            stmts[5].0
        );
        assert!(
            stmts[6].0.contains("\"sys_user_positions\""),
            "{}",
            stmts[6].0
        );
        assert_eq!(stmts[7].0, "COMMIT");
        assert!(stmts[8].0.contains("\"sys_user_roles\""), "{}", stmts[8].0);
        // The credential is a USERNAME / PASSWORD_HASH row carrying a
        // bcrypt hash — never the plaintext.
        assert!(
            has_string(&stmts[2].1, |s| s == "USERNAME"),
            "{:?}",
            stmts[2].1
        );
        assert!(
            has_string(&stmts[2].1, |s| s == "PASSWORD_HASH"),
            "{:?}",
            stmts[2].1
        );
        assert!(
            has_string(&stmts[2].1, |s| s == "user9"),
            "{:?}",
            stmts[2].1
        );
        assert!(
            has_string(&stmts[2].1, |s| s.starts_with("$2")),
            "{:?}",
            stmts[2].1
        );
        assert!(
            !has_string(&stmts[2].1, |s| s == "s3cret"),
            "{:?}",
            stmts[2].1
        );

        // Without explicit roles the tenant:user role is looked up; a
        // miss binds nothing, and the default password is used.
        let state = Script::new()
            .q([user(9)])
            .q([credential(1, 9)])
            .none()
            .none()
            .none()
            .none()
            .q([tenant(2, "ACME")])
            .state();
        let created = svc_of(&state)
            .create(Request::new(CreateUserRequest {
                data: Some(identityv1::User {
                    tenant_id: Some(2),
                    username: Some("bob".into()),
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(created.role_ids.is_empty());
        let stmts = statements(&state.db);
        assert_eq!(
            stmts.len(),
            9,
            "{:#?}",
            stmts.iter().map(|s| &s.0).collect::<Vec<_>>()
        );
        assert!(stmts[3].0.contains("\"sys_roles\""), "{}", stmts[3].0);
        assert!(
            has_string(&stmts[3].1, |s| s == "tenant:user"),
            "{:?}",
            stmts[3].1
        );
        // A hit binds the default role to the new user.
        let state = Script::new()
            .q([user(9)])
            .q([credential(1, 9)])
            .q([role(5, "tenant:user", "用户")])
            .q([user_role(1, 9, 5)])
            .q([user_role(1, 9, 5)])
            .none()
            .none()
            .q([role(5, "tenant:user", "用户")])
            .q([tenant(2, "ACME")])
            .state();
        let created = svc_of(&state)
            .create(Request::new(CreateUserRequest {
                data: Some(identityv1::User {
                    tenant_id: Some(2),
                    username: Some("carol".into()),
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(created.role_ids, [5]);
        let stmts = statements(&state.db);
        assert_eq!(stmts.len(), 11);
        assert!(
            stmts[4].0.starts_with("INSERT INTO \"sys_user_roles\""),
            "{}",
            stmts[4].0
        );

        // A failing statement anywhere in the chain surfaces as Internal.
        let err = svc_of(&state_bare())
            .create(Request::new(CreateUserRequest {
                data: Some(identityv1::User::default()),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
        let state = Script::new().q([user(9)]).state();
        let err = svc_of(&state)
            .create(Request::new(CreateUserRequest {
                data: Some(identityv1::User::default()),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    // ── update ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn update_patches_the_profile_the_password_and_the_bindings() {
        // A missing row is not found.
        let err = svc_of(&Script::new().none().state())
            .update(Request::new(UpdateUserRequest {
                id: 7,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!((err.code(), err.message()), (tonic::Code::NotFound, "user"));

        // No data, no password: the timestamp-only write.
        let state = Script::new().q([user(7)]).q([user(7)]).state();
        svc_of(&state)
            .update(Request::new(UpdateUserRequest {
                id: 7,
                ..Default::default()
            }))
            .await
            .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[0].contains(r#""sys_users"."id" = $1"#), "{}", log[0]);
        assert!(log[1].starts_with("UPDATE \"sys_users\""), "{}", log[1]);

        // The data patches and the password re-hashes the credential row.
        let state = Script::new()
            .q([user(7)])
            .q([user(7)])
            .q([credential(1, 7)])
            .q([credential(1, 7)])
            .state();
        svc_of(&state)
            .update(Request::new(UpdateUserRequest {
                id: 7,
                data: Some(identityv1::User {
                    nickname: Some("爱丽丝".into()),
                    realname: Some("Alice Liddell".into()),
                    email: Some("alice@example.com".into()),
                    mobile: Some("13800000000".into()),
                    avatar: Some("a.png".into()),
                    status: Some(0),
                    ..Default::default()
                }),
                password: Some("new-pass".into()),
                ..Default::default()
            }))
            .await
            .unwrap();
        let stmts = statements(&state.db);
        assert_eq!(stmts.len(), 4);
        assert!(
            stmts[1].0.starts_with("UPDATE \"sys_users\""),
            "{}",
            stmts[1].0
        );
        assert!(stmts[1].0.contains("\"status\" = "), "{}", stmts[1].0);
        assert!(
            has_string(&stmts[1].1, |s| s == "DISABLED"),
            "{:?}",
            stmts[1].1
        );
        assert!(
            stmts[2].0.contains("\"sys_user_credentials\""),
            "{}",
            stmts[2].0
        );
        assert!(
            stmts[3].0.starts_with("UPDATE \"sys_user_credentials\""),
            "{}",
            stmts[3].0
        );
        assert!(
            has_string(&stmts[3].1, |s| s.starts_with("$2")),
            "{:?}",
            stmts[3].1
        );

        // An empty password is ignored; a non-NORMAL status stays so.
        let state = Script::new().q([user(7)]).q([user(7)]).state();
        svc_of(&state)
            .update(Request::new(UpdateUserRequest {
                id: 7,
                password: Some(String::new()),
                data: Some(identityv1::User {
                    status: Some(2),
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .unwrap();
        let stmts = statements(&state.db);
        assert_eq!(stmts.len(), 2);
        assert!(
            has_string(&stmts[1].1, |s| s == "DISABLED"),
            "{:?}",
            stmts[1].1
        );

        // A password without a credential row is not found.
        let state = Script::new().q([user(7)]).q([user(7)]).none().state();
        let err = svc_of(&state)
            .update(Request::new(UpdateUserRequest {
                id: 7,
                password: Some("x".into()),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "credential")
        );

        // The org/position bindings rebuild in one transaction
        // (deduplicated, positive only).
        let state = Script::new()
            .q([user(7)])
            .q([user(7)])
            .exec(1)
            .q([user_org_unit(1, 7, 21)])
            .q([user_org_unit(2, 7, 22)])
            .exec(1)
            .q([user_position(1, 7, 31)])
            .state();
        svc_of(&state)
            .update(Request::new(UpdateUserRequest {
                id: 7,
                data: Some(identityv1::User {
                    org_unit_ids: vec![21, 21, 0],
                    org_unit_id: Some(22),
                    position_ids: vec![31],
                    position_id: Some(0),
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 9);
        assert_eq!(log[2], "BEGIN");
        assert!(
            log[3].starts_with("DELETE FROM \"sys_user_org_units\""),
            "{}",
            log[3]
        );
        assert!(
            log[4].starts_with("INSERT INTO \"sys_user_org_units\""),
            "{}",
            log[4]
        );
        assert!(
            log[5].starts_with("INSERT INTO \"sys_user_org_units\""),
            "{}",
            log[5]
        );
        assert!(
            log[6].starts_with("DELETE FROM \"sys_user_positions\""),
            "{}",
            log[6]
        );
        assert!(
            log[7].starts_with("INSERT INTO \"sys_user_positions\""),
            "{}",
            log[7]
        );
        assert_eq!(log[8], "COMMIT");

        // Org units alone leave the positions untouched.
        let state = Script::new()
            .q([user(7)])
            .q([user(7)])
            .exec(1)
            .q([user_org_unit(1, 7, 21)])
            .state();
        svc_of(&state)
            .update(Request::new(UpdateUserRequest {
                id: 7,
                data: Some(identityv1::User {
                    org_unit_ids: vec![21],
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 6);
        assert!(!log.iter().any(|s| s.contains("\"sys_user_positions\"")));

        // A failing profile write, or a failing rebuild, surfaces as Internal.
        let err = svc_of(&Script::new().q([user(7)]).state())
            .update(Request::new(UpdateUserRequest {
                id: 7,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
        let state = Script::new().q([user(7)]).q([user(7)]).state();
        let err = svc_of(&state)
            .update(Request::new(UpdateUserRequest {
                id: 7,
                data: Some(identityv1::User {
                    org_unit_ids: vec![21],
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    // ── delete ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn delete_guards_the_identity_the_scope_and_the_admin() {
        let req = |q: Option<DeleteBy>, user_id: &'static str, tenant: &'static str| {
            let mut request = Request::new(DeleteUserRequest {
                query_by: q,
                ..Default::default()
            });
            request
                .metadata_mut()
                .insert("x-user-id", user_id.parse().unwrap());
            request
                .metadata_mut()
                .insert("x-tenant-id", tenant.parse().unwrap());
            request
        };
        // The operator identity is mandatory.
        let err = svc_of(&state_bare())
            .delete(Request::new(DeleteUserRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::Unauthenticated, "user identity required")
        );
        // Only the id discriminator deletes.
        let svc = svc_of(&state_bare());
        let err = svc.delete(req(None, "7", "0")).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required")
        );
        let err = svc
            .delete(req(Some(DeleteBy::Username("bob".into())), "7", "0"))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "query_by required");
        // A missing target is not found.
        let err = svc_of(&Script::new().none().state())
            .delete(req(Some(DeleteBy::Id(9)), "7", "0"))
            .await
            .unwrap_err();
        assert_eq!((err.code(), err.message()), (tonic::Code::NotFound, "user"));
        // A tenant operator cannot see another tenant's user.
        let err = svc_of(&Script::new().q([user(9)]).state())
            .delete(req(Some(DeleteBy::Id(9)), "7", "3"))
            .await
            .unwrap_err();
        assert_eq!((err.code(), err.message()), (tonic::Code::NotFound, "user"));
        // The scope check leads the admin guard.
        let platform_admin = sys_users::Model {
            tenant_id: Some(0),
            ..user(1)
        };
        let err = svc_of(&Script::new().q([platform_admin.clone()]).state())
            .delete(req(Some(DeleteBy::Id(1)), "7", "3"))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "user");
        // The default admin is protected — by id, and by name on the platform.
        let err = svc_of(&Script::new().q([platform_admin]).state())
            .delete(req(Some(DeleteBy::Id(1)), "7", "0"))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (
                tonic::Code::InvalidArgument,
                "default admin cannot be deleted"
            )
        );
        let named_admin = sys_users::Model {
            username: Some("admin".into()),
            tenant_id: Some(0),
            ..user(5)
        };
        let err = svc_of(&Script::new().q([named_admin]).state())
            .delete(req(Some(DeleteBy::Id(5)), "7", "0"))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "default admin cannot be deleted");
        // Nobody deletes themselves.
        let err = svc_of(&Script::new().q([user(7)]).state())
            .delete(req(Some(DeleteBy::Id(7)), "7", "0"))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "cannot delete yourself")
        );

        // The cascade: one transaction, the user then its four relation
        // tables. A tenant's own "admin" is not the default admin.
        let tenant_admin = sys_users::Model {
            username: Some("admin".into()),
            ..user(5)
        };
        let state = Script::new()
            .q([tenant_admin])
            .exec(1)
            .exec(1)
            .exec(1)
            .exec(1)
            .exec(1)
            .state();
        svc_of(&state)
            .delete(req(Some(DeleteBy::Id(5)), "7", "0"))
            .await
            .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 8);
        assert_eq!(log[0], "BEGIN");
        assert!(log[1].contains(r#""sys_users"."id" = $1"#), "{}", log[1]);
        assert!(
            log[2].starts_with("DELETE FROM \"sys_users\""),
            "{}",
            log[2]
        );
        assert!(
            log[3].starts_with("DELETE FROM \"sys_user_credentials\""),
            "{}",
            log[3]
        );
        assert!(
            log[4].starts_with("DELETE FROM \"sys_user_roles\""),
            "{}",
            log[4]
        );
        assert!(
            log[5].starts_with("DELETE FROM \"sys_user_org_units\""),
            "{}",
            log[5]
        );
        assert!(
            log[6].starts_with("DELETE FROM \"sys_user_positions\""),
            "{}",
            log[6]
        );
        assert_eq!(log[7], "COMMIT");
        // A failing statement in the cascade surfaces as Internal.
        let state = Script::new().q([user(9)]).exec(1).exec(1).state();
        let err = svc_of(&state)
            .delete(req(Some(DeleteBy::Id(9)), "7", "0"))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    // ── user_exists ───────────────────────────────────────────────────

    #[tokio::test]
    async fn user_exists_resolves_by_id_or_username() {
        let req = |q: Option<ExistsBy>| Request::new(UserExistsRequest { query_by: q });
        let svc = svc_of(&Script::new().q([user(7)]).state());
        assert!(
            svc.user_exists(req(Some(ExistsBy::Id(7))))
                .await
                .unwrap()
                .into_inner()
                .exist
        );
        let state = Script::new().q([user(7)]).state();
        assert!(
            svc_of(&state)
                .user_exists(req(Some(ExistsBy::Username("user7".into()))))
                .await
                .unwrap()
                .into_inner()
                .exist
        );
        assert!(
            sql_log(&state.db)[0].contains(r#""sys_users"."username" = $1"#),
            "{}",
            sql_log(&state.db)[0]
        );
        let state = Script::new().none().state();
        assert!(
            !svc_of(&state)
                .user_exists(req(Some(ExistsBy::Id(9))))
                .await
                .unwrap()
                .into_inner()
                .exist
        );
        let err = svc_of(&state_bare())
            .user_exists(req(None))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required")
        );
        let err = svc_of(&state_bare())
            .user_exists(req(Some(ExistsBy::Id(7))))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
