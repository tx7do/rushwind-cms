//! The org-unit service — the org-tree CRUD over the golden schema;
//! the materialized path walk follows the reference's ComputeTreePath
//! (org_unit_service.go).

use std::sync::Arc;

use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, Set, TransactionTrait};
use tonic::{Request, Response, Status};

use crate::state::{bad, db_status, ts_from_proto, AppState};
use store::entities::{sys_org_units, sys_user_org_units, sys_users};
use store::paging::fetch_paged;

use crate::data::org_unit_repo;
use proto::proto::identity::service::v1 as identityv1;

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

fn compute_tree_path(parent_path: &str, node_id: i64) -> String {
    if parent_path.is_empty() {
        return "/".to_string();
    }
    let mut parent = parent_path.to_string();
    if !parent.ends_with('/') {
        parent.push('/');
    }
    format!("{parent}{node_id}/")
}

/// protojson Timestamp → the timestamptz column form.
pub(crate) fn ts_to_column(
    v: Option<pbjson_types::Timestamp>,
) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    v.and_then(|v| ts_from_proto(&v))
}

// ── OrgUnit ──────────────────────────────────────────────────────────

fn org_unit_proto(r: sys_org_units::Model) -> identityv1::OrgUnit {
    identityv1::OrgUnit {
        id: Some(r.id),
        name: Some(r.name),
        code: r.code,
        path: r.path,
        status: Some(1),
        sort_order: r.sort_order.map(|v| v as u32),
        leader_id: r.leader_id,
        tenant_id: r.tenant_id,
        remark: r.remark,
        description: r.description,
        r#type: Some(1),
        ..Default::default()
    }
}

/// 响应名面回填（参照 enrichRelations：LeaderName/ContactUserName 按
/// username 回填，沿 children 递归；best-effort）。
async fn bind_user_names(state: &AppState, items: &mut [identityv1::OrgUnit]) {
    let ids: std::collections::BTreeSet<i64> = items
        .iter()
        .flat_map(|o| [o.leader_id, o.contact_user_id].into_iter().flatten())
        .collect();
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
    fill_user_names(items, &users);
}

fn fill_user_names(
    items: &mut [identityv1::OrgUnit],
    users: &std::collections::HashMap<i64, String>,
) {
    for o in items {
        if let Some(lid) = o.leader_id {
            o.leader_name = users.get(&lid).cloned();
        }
        if let Some(cid) = o.contact_user_id {
            o.contact_user_name = users.get(&cid).cloned();
        }
        fill_user_names(&mut o.children, users);
    }
}

pub struct OrgUnitService {
    pub state: Arc<AppState>,
}

#[async_trait::async_trait]
impl identityv1::org_unit_service_server::OrgUnitService for OrgUnitService {
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<identityv1::ListOrgUnitResponse>, Status> {
        let (rows, total) = fetch_paged(
            &self.state.db,
            sys_org_units::Entity::find(),
            &request.into_inner(),
        )
        .await
        .map_err(|e| Status::internal(e.message))?;
        let mut items: Vec<identityv1::OrgUnit> = rows.into_iter().map(org_unit_proto).collect();
        bind_user_names(&self.state, &mut items).await;
        Ok(Response::new(identityv1::ListOrgUnitResponse {
            items,
            total: total as i64,
        }))
    }

    async fn count(
        &self,
        _request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<identityv1::CountOrgUnitResponse>, Status> {
        let total = sys_org_units::Entity::find()
            .count(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(identityv1::CountOrgUnitResponse {
            count: total as i64,
        }))
    }

    async fn get(
        &self,
        request: Request<identityv1::GetOrgUnitRequest>,
    ) -> Result<Response<identityv1::OrgUnit>, Status> {
        let req = request.into_inner();
        let Some(identityv1::get_org_unit_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        let row = org_unit_repo::org_units_by_id(&self.state.db, id).await?;
        let mut org = org_unit_proto(row);
        bind_user_names(&self.state, std::slice::from_mut(&mut org)).await;
        Ok(Response::new(org))
    }

    async fn create(
        &self,
        request: Request<identityv1::CreateOrgUnitRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        let txn = self.state.db.begin().await.map_err(db_status)?;
        let mut a = sys_org_units::ActiveModel {
            tenant_id: Set(data.tenant_id),
            name: Set(data.name.unwrap_or_default()),
            code: Set(data.code),
            parent_id: Set(data.parent_id),
            sort_order: Set(data.sort_order.map(|v| v as i64)),
            leader_id: Set(data.leader_id),
            description: Set(data.description),
            remark: Set(data.remark),
            external_id: Set(data.external_id),
            is_legal_entity: Set(data.is_legal_entity),
            registration_number: Set(data.registration_number),
            tax_id: Set(data.tax_id),
            legal_entity_org_id: Set(data.legal_entity_org_id),
            address: Set(data.address),
            phone: Set(data.phone),
            email: Set(data.email),
            timezone: Set(data.timezone),
            country: Set(data.country),
            latitude: Set(data.latitude),
            longitude: Set(data.longitude),
            start_at: Set(ts_to_column(data.start_at)),
            end_at: Set(ts_to_column(data.end_at)),
            contact_user_id: Set(data.contact_user_id),
            created_by: Set(data.created_by),
            created_at: Set(Some(store::now())),
            ..Default::default()
        };
        if let Some(id) = data.id {
            a.id = Set(id);
        }
        if let Some(name) = data
            .status
            .and_then(enum_name!(identityv1::org_unit::Status))
        {
            a.status = Set(name);
        }
        if let Some(name) = data.r#type.and_then(enum_name!(identityv1::org_unit::Type)) {
            a.r#type = Set(name);
        }
        let row = org_unit_repo::insert_org_units(&txn, a).await?;
        // The tree path is derived (parent's path + own id) and written
        // back — the reference computes it in the same transaction.
        let parent_path = match data.parent_id {
            Some(pid) => org_unit_repo::org_units_by_id(&txn, pid)
                .await?
                .path
                .unwrap_or_default(),
            None => String::new(),
        };
        let new_id = row.id;
        let mut a: sys_org_units::ActiveModel = row.into();
        a.path = Set(Some(compute_tree_path(&parent_path, new_id)));
        org_unit_repo::update_org_units(&txn, a).await?;
        txn.commit().await.map_err(db_status)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn update(
        &self,
        request: Request<identityv1::UpdateOrgUnitRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        // 不存在则创建
        if req.allow_missing.unwrap_or(false)
            && org_unit_repo::org_units_by_id(&self.state.db, req.id)
                .await
                .is_err()
        {
            let mut create_data = data;
            create_data.created_by = create_data.updated_by;
            create_data.updated_by = None;
            Self {
                state: Arc::clone(&self.state),
            }
            .create(Request::new(identityv1::CreateOrgUnitRequest {
                data: Some(create_data),
            }))
            .await?;
            return Ok(Response::new(pbjson_types::Empty {}));
        }
        let mut a = sys_org_units::ActiveModel {
            id: Set(req.id),
            ..Default::default()
        };
        if let Some(v) = data.name {
            a.name = Set(v);
        }
        if let Some(v) = data.code {
            a.code = Set(Some(v));
        }
        if let Some(name) = data
            .status
            .and_then(enum_name!(identityv1::org_unit::Status))
        {
            a.status = Set(name);
        }
        if let Some(name) = data.r#type.and_then(enum_name!(identityv1::org_unit::Type)) {
            a.r#type = Set(name);
        }
        if let Some(v) = data.parent_id {
            a.parent_id = Set(Some(v));
        }
        if let Some(v) = data.sort_order {
            a.sort_order = Set(Some(v as i64));
        }
        if let Some(v) = data.leader_id {
            a.leader_id = Set(Some(v));
        }
        if let Some(v) = data.description {
            a.description = Set(Some(v));
        }
        if let Some(v) = data.remark {
            a.remark = Set(Some(v));
        }
        if let Some(v) = data.external_id {
            a.external_id = Set(Some(v));
        }
        if let Some(v) = data.is_legal_entity {
            a.is_legal_entity = Set(Some(v));
        }
        if let Some(v) = data.registration_number {
            a.registration_number = Set(Some(v));
        }
        if let Some(v) = data.tax_id {
            a.tax_id = Set(Some(v));
        }
        if let Some(v) = data.legal_entity_org_id {
            a.legal_entity_org_id = Set(Some(v));
        }
        if let Some(v) = data.address {
            a.address = Set(Some(v));
        }
        if let Some(v) = data.phone {
            a.phone = Set(Some(v));
        }
        if let Some(v) = data.email {
            a.email = Set(Some(v));
        }
        if let Some(v) = data.timezone {
            a.timezone = Set(Some(v));
        }
        if let Some(v) = data.country {
            a.country = Set(Some(v));
        }
        if let Some(v) = data.latitude {
            a.latitude = Set(Some(v));
        }
        if let Some(v) = data.longitude {
            a.longitude = Set(Some(v));
        }
        if data.start_at.is_some() {
            a.start_at = Set(ts_to_column(data.start_at));
        }
        if data.end_at.is_some() {
            a.end_at = Set(ts_to_column(data.end_at));
        }
        if let Some(v) = data.contact_user_id {
            a.contact_user_id = Set(Some(v));
        }
        a.updated_at = Set(Some(store::now()));
        sys_org_units::Entity::update_many()
            .set(a)
            .filter(sys_org_units::Column::Id.eq(req.id))
            .exec(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn delete(
        &self,
        request: Request<identityv1::DeleteOrgUnitRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(identityv1::delete_org_unit_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        // 级联删除全部子孙节点，用户-组织绑定随之清除（参照
        // CleanRelationsByOrgUnitIDs：org_unit_id 键不带租户谓词）。
        let mut ids = org_unit_repo::org_unit_descendant_ids(&self.state.db, id).await?;
        ids.push(id);
        sys_user_org_units::Entity::delete_many()
            .filter(sys_user_org_units::Column::OrgUnitId.is_in(&ids))
            .exec(&self.state.db)
            .await
            .map_err(db_status)?;
        sys_org_units::Entity::delete_many()
            .filter(sys_org_units::Column::Id.is_in(ids))
            .exec(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }
}

#[cfg(test)]
mod tests {
    use super::compute_tree_path;

    // ── compute_tree_path ───────────────────────────────────────────
    // The reference's materialized path convention: a root row's path
    // is exactly "/", every other row appends `id/` to its parent.

    #[test]
    fn tree_path_root_is_the_bare_slash() {
        // The parent path is irrelevant for the empty form — a root
        // insert passes "" regardless of the node id.
        assert_eq!(compute_tree_path("", 1), "/");
        assert_eq!(compute_tree_path("", 42), "/");
    }

    #[test]
    fn tree_path_appends_the_id_under_the_parent() {
        assert_eq!(compute_tree_path("/", 2), "/2/");
        assert_eq!(compute_tree_path("/1/", 2), "/1/2/");
        assert_eq!(compute_tree_path("/1", 2), "/1/2/");
        assert_eq!(compute_tree_path("/1/2/", 3), "/1/2/3/");
    }

    #[test]
    fn tree_path_normalizes_a_missing_parent_trailing_slash() {
        // A bare segment still becomes a proper directory form.
        assert_eq!(compute_tree_path("1", 2), "1/2/");
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use identityv1::delete_org_unit_request::QueryBy as DeleteBy;
    use identityv1::get_org_unit_request::QueryBy as GetBy;
    use identityv1::org_unit_service_server::OrgUnitService as _;
    use identityv1::{
        CreateOrgUnitRequest, DeleteOrgUnitRequest, GetOrgUnitRequest, OrgUnit,
        UpdateOrgUnitRequest,
    };
    use proto::proto::pagination::PagingRequest;
    use std::collections::HashMap;

    // ── the fixtures ──────────────────────────────────────────────────

    fn unit(id: i64, parent_id: Option<i64>) -> sys_org_units::Model {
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
            tenant_id: Some(3),
            remark: None,
            description: None,
            path: Some(format!("/{id}/")),
            name: format!("unit-{id}"),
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
            parent_id,
        }
    }

    fn user(id: i64, name: &str) -> sys_users::Model {
        sys_users::Model {
            id,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            remark: None,
            tenant_id: Some(3),
            username: Some(name.into()),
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

    fn svc_of(state: &Arc<AppState>) -> OrgUnitService {
        OrgUnitService {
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

    fn ts() -> pbjson_types::Timestamp {
        pbjson_types::Timestamp {
            seconds: 1_700_000_000,
            nanos: 0,
        }
    }

    // ── the private helpers ───────────────────────────────────────────

    #[test]
    fn ts_to_column_converts_or_drops() {
        assert_eq!(ts_to_column(None), None);
        let got = ts_to_column(Some(pbjson_types::Timestamp {
            seconds: 1_700_000_000,
            nanos: 500_000_000,
        }))
        .unwrap();
        assert_eq!(
            (got.timestamp(), got.timestamp_subsec_nanos()),
            (1_700_000_000, 500_000_000)
        );
        // Instants outside chrono's range answer None.
        assert_eq!(
            ts_to_column(Some(pbjson_types::Timestamp {
                seconds: i64::MAX,
                nanos: 0
            })),
            None
        );
        assert_eq!(
            ts_to_column(Some(pbjson_types::Timestamp {
                seconds: i64::MIN,
                nanos: 0
            })),
            None
        );
    }

    #[test]
    fn fill_user_names_walks_the_children() {
        let users: HashMap<i64, String> = [(7, "leader".to_string()), (8, "contact".to_string())]
            .into_iter()
            .collect();
        let mut items = vec![OrgUnit {
            leader_id: Some(7),
            contact_user_id: Some(8),
            children: vec![OrgUnit {
                leader_id: Some(8),
                contact_user_id: Some(99),
                ..Default::default()
            }],
            ..Default::default()
        }];
        fill_user_names(&mut items, &users);
        assert_eq!(items[0].leader_name.as_deref(), Some("leader"));
        assert_eq!(items[0].contact_user_name.as_deref(), Some("contact"));
        assert_eq!(items[0].children[0].leader_name.as_deref(), Some("contact"));
        // An unknown user id keeps the name absent.
        assert_eq!(items[0].children[0].contact_user_name, None);
        // An item without ids has nothing to bind.
        let mut plain = vec![OrgUnit::default()];
        fill_user_names(&mut plain, &users);
        assert_eq!(
            (
                plain[0].leader_name.as_deref(),
                plain[0].contact_user_name.as_deref()
            ),
            (None, None)
        );
    }

    #[test]
    fn org_unit_proto_maps_the_row_with_the_fixed_discriminants() {
        let p = org_unit_proto(unit(4, Some(1)));
        assert_eq!(p.id, Some(4));
        assert_eq!(p.name.as_deref(), Some("unit-4"));
        assert_eq!(p.path.as_deref(), Some("/4/"));
        assert_eq!(p.tenant_id, Some(3));
        assert_eq!(p.parent_id, None);
        assert_eq!(p.status, Some(1));
        assert_eq!(p.r#type, Some(1));
        assert!(p.created_at.is_none());
    }

    // ── list / count / get ────────────────────────────────────────────

    #[tokio::test]
    async fn list_backfills_the_leader_and_contact_names() {
        let state = Script::new()
            .q([count_row(2)])
            .q([
                sys_org_units::Model {
                    leader_id: Some(7),
                    contact_user_id: Some(8),
                    ..unit(1, None)
                },
                unit(2, Some(1)),
            ])
            .q([user(7, "leader"), user(8, "contact")])
            .state();
        let resp = svc_of(&state)
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.total, 2);
        assert_eq!(resp.items[0].leader_name.as_deref(), Some("leader"));
        assert_eq!(resp.items[0].contact_user_name, None);
        assert_eq!(resp.items[1].leader_name, None);
        assert_eq!(sql_log(&state.db).len(), 3, "count, page, the name batch");

        // No names to bind: no lookup.
        let state = Script::new().q([count_row(1)]).q([unit(1, None)]).state();
        svc_of(&state)
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap();
        assert_eq!(sql_log(&state.db).len(), 2);
        // The lookup is best-effort.
        let state = Script::new()
            .q([count_row(1)])
            .q([sys_org_units::Model {
                leader_id: Some(7),
                ..unit(1, None)
            }])
            .state();
        let resp = svc_of(&state)
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.items[0].leader_id, Some(7));
        assert_eq!(resp.items[0].leader_name, None);
        // The page failing answers Internal.
        let err = svc_of(&Script::new().q([count_row(1)]).q_err(db_err()).state())
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn count_reads_the_aggregate() {
        let svc = svc_of(&Script::new().q([count_row(12)]).state());
        let resp = svc
            .count(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.count, 12);
        let err = svc_of(&Script::new().q_err(db_err()).state())
            .count(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn get_requires_the_id_and_binds_the_names() {
        let req = |q: Option<GetBy>| {
            Request::new(GetOrgUnitRequest {
                query_by: q,
                ..Default::default()
            })
        };
        let state = Script::new()
            .q([sys_org_units::Model {
                leader_id: Some(7),
                ..unit(4, Some(1))
            }])
            .q([user(7, "leader")])
            .state();
        let got = svc_of(&state)
            .get(req(Some(GetBy::Id(4))))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(4));
        assert_eq!(got.leader_name.as_deref(), Some("leader"));

        let err = svc_of(&state_bare()).get(req(None)).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required")
        );
        let err = svc_of(&Script::new().none().state())
            .get(req(Some(GetBy::Id(4))))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "org units not found")
        );
        let err = svc_of(&state_bare())
            .get(req(Some(GetBy::Id(4))))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    // ── create ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn create_writes_the_row_then_derives_the_tree_path() {
        let svc = svc_of(&state_bare());
        let err = svc
            .create(Request::new(CreateOrgUnitRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        // A root node: the path is the bare slash. The enum ordinals
        // store as their names; the explicit id is honoured.
        let state = Script::new().q([unit(9, None)]).q([unit(9, None)]).state();
        svc_of(&state)
            .create(Request::new(CreateOrgUnitRequest {
                data: Some(OrgUnit {
                    id: Some(9),
                    name: Some("总部".into()),
                    status: Some(1),
                    r#type: Some(2),
                    ..Default::default()
                }),
            }))
            .await
            .unwrap();
        let stmts = statements(&state.db);
        assert_eq!(stmts.len(), 4);
        assert_eq!(stmts[0].0, "BEGIN");
        assert!(
            stmts[1].0.starts_with("INSERT INTO \"sys_org_units\""),
            "{}",
            stmts[1].0
        );
        assert!(
            has_string(&stmts[1].1, |s| s == "ON")
                && has_string(&stmts[1].1, |s| s == "DEPARTMENT"),
            "{:?}",
            stmts[1].1
        );
        assert!(has_bigint(&stmts[1].1, 9), "{:?}", stmts[1].1);
        assert!(
            stmts[2].0.starts_with("UPDATE \"sys_org_units\""),
            "{}",
            stmts[2].0
        );
        assert!(has_string(&stmts[2].1, |s| s == "/"), "{:?}", stmts[2].1);
        assert_eq!(stmts[3].0, "COMMIT");

        // A child node reads the parent's path and appends its own id;
        // unknown enum ordinals leave the columns unset.
        let state = Script::new()
            .q([unit(9, Some(4))])
            .q([unit(4, None)])
            .q([unit(9, Some(4))])
            .state();
        svc_of(&state)
            .create(Request::new(CreateOrgUnitRequest {
                data: Some(OrgUnit {
                    name: Some("研发部".into()),
                    parent_id: Some(4),
                    status: Some(99),
                    r#type: Some(-1),
                    ..Default::default()
                }),
            }))
            .await
            .unwrap();
        let stmts = statements(&state.db);
        assert_eq!(stmts.len(), 5);
        assert!(
            stmts[2].0.contains(r#""sys_org_units"."id" = $1"#),
            "the parent read: {}",
            stmts[2].0
        );
        assert!(
            has_string(&stmts[3].1, |s| s == "/4/9/"),
            "{:?}",
            stmts[3].1
        );
        assert!(
            !has_string(&stmts[1].1, |s| s == "ON")
                && !has_string(&stmts[1].1, |s| s == "DEPARTMENT"),
            "{:?}",
            stmts[1].1
        );

        // A missing parent aborts the write-back.
        let state = Script::new().q([unit(9, Some(4))]).none().state();
        let err = svc_of(&state)
            .create(Request::new(CreateOrgUnitRequest {
                data: Some(OrgUnit {
                    parent_id: Some(4),
                    ..Default::default()
                }),
            }))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "org units not found")
        );
        // A failing insert surfaces as Internal.
        let err = svc
            .create(Request::new(CreateOrgUnitRequest {
                data: Some(OrgUnit::default()),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    // ── update ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn update_rewrites_the_present_columns_or_creates_on_allow_missing() {
        let svc = svc_of(&state_bare());
        let err = svc
            .update(Request::new(UpdateOrgUnitRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        // allow_missing on an absent row routes to the create face: the
        // probe, then the create's own transaction.
        let state = Script::new()
            .none()
            .q([unit(9, None)])
            .q([unit(9, None)])
            .state();
        svc_of(&state)
            .update(Request::new(UpdateOrgUnitRequest {
                id: 9,
                allow_missing: Some(true),
                data: Some(OrgUnit {
                    name: Some("总部".into()),
                    updated_by: Some(42),
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .unwrap();
        let stmts = statements(&state.db);
        assert_eq!(stmts.len(), 5);
        assert!(stmts[0].0.contains("\"sys_org_units\""), "{}", stmts[0].0);
        assert_eq!(stmts[1].0, "BEGIN");
        assert!(
            stmts[2].0.starts_with("INSERT INTO \"sys_org_units\""),
            "{}",
            stmts[2].0
        );
        // created_by takes updated_by's place on the create face.
        assert!(has_bigint(&stmts[2].1, 42), "{:?}", stmts[2].1);

        // allow_missing on an existing row is the ordinary update: every
        // present column rides one UPDATE.
        let full = OrgUnit {
            name: Some("总部".into()),
            code: Some("hq".into()),
            status: Some(0),
            r#type: Some(1),
            parent_id: Some(2),
            sort_order: Some(3),
            leader_id: Some(7),
            description: Some("d".into()),
            remark: Some("r".into()),
            external_id: Some("ext".into()),
            is_legal_entity: Some(true),
            registration_number: Some("reg".into()),
            tax_id: Some("tax".into()),
            legal_entity_org_id: Some(3),
            address: Some("a".into()),
            phone: Some("p".into()),
            email: Some("e".into()),
            timezone: Some("UTC".into()),
            country: Some("CN".into()),
            latitude: Some(1.5),
            longitude: Some(2.5),
            start_at: Some(ts()),
            end_at: Some(ts()),
            contact_user_id: Some(8),
            ..Default::default()
        };
        let state = Script::new().q([unit(9, None)]).exec(1).state();
        svc_of(&state)
            .update(Request::new(UpdateOrgUnitRequest {
                id: 9,
                allow_missing: Some(true),
                data: Some(full),
                ..Default::default()
            }))
            .await
            .unwrap();
        let stmts = statements(&state.db);
        assert_eq!(stmts.len(), 2);
        assert!(
            stmts[1].0.starts_with("UPDATE \"sys_org_units\""),
            "{}",
            stmts[1].0
        );
        for column in [
            "\"name\" = ",
            "\"code\" = ",
            "\"status\" = ",
            "\"type\" = ",
            "\"parent_id\" = ",
            "\"sort_order\" = ",
            "\"leader_id\" = ",
            "\"description\" = ",
            "\"remark\" = ",
            "\"external_id\" = ",
            "\"is_legal_entity\" = ",
            "\"registration_number\" = ",
            "\"tax_id\" = ",
            "\"legal_entity_org_id\" = ",
            "\"address\" = ",
            "\"phone\" = ",
            "\"email\" = ",
            "\"timezone\" = ",
            "\"country\" = ",
            "\"latitude\" = ",
            "\"longitude\" = ",
            "\"start_at\" = ",
            "\"end_at\" = ",
            "\"contact_user_id\" = ",
            "\"updated_at\" = ",
        ] {
            assert!(
                stmts[1].0.contains(column),
                "{column:?} missing from {}",
                stmts[1].0
            );
        }
        assert!(
            has_string(&stmts[1].1, |s| s == "OFF") && has_string(&stmts[1].1, |s| s == "DIVISION"),
            "{:?}",
            stmts[1].1
        );

        // Without allow_missing the row is never probed: the UPDATE runs
        // regardless of the row's existence.
        let state = Script::new().exec(1).state();
        svc_of(&state)
            .update(Request::new(UpdateOrgUnitRequest {
                id: 9,
                data: Some(OrgUnit {
                    name: Some("x".into()),
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .unwrap();
        assert_eq!(sql_log(&state.db).len(), 1);
        // A failing write surfaces as Internal.
        let err = svc
            .update(Request::new(UpdateOrgUnitRequest {
                id: 9,
                data: Some(OrgUnit::default()),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    // ── delete ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn delete_sweeps_the_descendants_and_their_user_bindings() {
        let svc = svc_of(&state_bare());
        let del = |id: i64| {
            Request::new(DeleteOrgUnitRequest {
                query_by: Some(DeleteBy::Id(id)),
            })
        };
        let err = svc
            .delete(Request::new(DeleteOrgUnitRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required")
        );
        // A leaf: the walk answers nothing, then the two deletes.
        let state = Script::new().none().exec(1).exec(1).state();
        svc_of(&state).delete(del(4)).await.unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 3);
        assert!(
            log[1].starts_with("DELETE FROM \"sys_user_org_units\""),
            "{}",
            log[1]
        );
        assert!(log[1].contains("\"org_unit_id\" IN ("), "{}", log[1]);
        assert!(
            log[2].starts_with("DELETE FROM \"sys_org_units\""),
            "{}",
            log[2]
        );
        // A branch: one walk level per depth, then the deletes.
        let state = Script::new()
            .q([unit(5, Some(4)), unit(6, Some(4))])
            .q([unit(7, Some(5))])
            .none()
            .exec(1)
            .exec(1)
            .state();
        svc_of(&state).delete(del(4)).await.unwrap();
        assert_eq!(sql_log(&state.db).len(), 5);
        // A failing walk, or a failing delete, surfaces as Internal.
        let err = svc.delete(del(4)).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
        let state = Script::new().none().state();
        let err = svc_of(&state).delete(del(4)).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
