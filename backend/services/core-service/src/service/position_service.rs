//! The position service — the position CRUD over the golden schema
//! (position_service.go).

use std::sync::Arc;

use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, Set};
use tonic::{Request, Response, Status};

use crate::data::position_repo;
use crate::service::org_unit_service::ts_to_column;
use crate::state::{bad, db_status, AppState};
use store::entities::{sys_org_units, sys_positions};
use store::paging::fetch_paged;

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

// ── Position ─────────────────────────────────────────────────────────

fn position_proto(r: sys_positions::Model) -> identityv1::Position {
    identityv1::Position {
        id: Some(r.id),
        name: Some(r.name),
        code: Some(r.code),
        headcount: Some(r.headcount as u32),
        sort_order: r.sort_order.map(|v| v as u32),
        status: Some(1),
        remark: r.remark,
        description: r.description,
        job_family: r.job_family,
        job_grade: r.job_grade,
        level: r.level,
        is_key_position: Some(r.is_key_position),
        tenant_id: r.tenant_id,
        ..Default::default()
    }
}

/// 组织名回填（参照 enrichRelations 的 OrgUnitName 面；best-effort）。
async fn bind_org_unit_names(state: &AppState, items: &mut [identityv1::Position]) {
    let ids: std::collections::BTreeSet<i64> = items.iter().filter_map(|p| p.org_unit_id).collect();
    if ids.is_empty() {
        return;
    }
    let orgs: std::collections::HashMap<i64, String> = sys_org_units::Entity::find()
        .filter(sys_org_units::Column::Id.is_in(ids))
        .all(&state.db)
        .await
        .unwrap_or_default()
        .into_iter()
        .map(|o| (o.id, o.name))
        .collect();
    for p in items {
        if let Some(oid) = p.org_unit_id {
            p.org_unit_name = orgs.get(&oid).cloned();
        }
    }
}

pub struct PositionService {
    pub state: Arc<AppState>,
}

#[async_trait::async_trait]
impl identityv1::position_service_server::PositionService for PositionService {
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<identityv1::ListPositionResponse>, Status> {
        let (rows, total) = fetch_paged(
            &self.state.db,
            sys_positions::Entity::find(),
            &request.into_inner(),
        )
        .await
        .map_err(|e| Status::internal(e.message))?;
        let mut items: Vec<identityv1::Position> = rows.into_iter().map(position_proto).collect();
        bind_org_unit_names(&self.state, &mut items).await;
        Ok(Response::new(identityv1::ListPositionResponse {
            items,
            total: total as i64,
        }))
    }

    async fn count(
        &self,
        _request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<identityv1::CountPositionResponse>, Status> {
        let total = sys_positions::Entity::find()
            .count(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(identityv1::CountPositionResponse {
            count: total as i64,
        }))
    }

    async fn get(
        &self,
        request: Request<identityv1::GetPositionRequest>,
    ) -> Result<Response<identityv1::Position>, Status> {
        let req = request.into_inner();
        let Some(identityv1::get_position_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        let row = position_repo::positions_by_id(&self.state.db, id).await?;
        let mut position = position_proto(row);
        bind_org_unit_names(&self.state, std::slice::from_mut(&mut position)).await;
        Ok(Response::new(position))
    }

    async fn create(
        &self,
        request: Request<identityv1::CreatePositionRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        let mut a = sys_positions::ActiveModel {
            tenant_id: Set(data.tenant_id),
            name: Set(data.name.unwrap_or_default()),
            code: Set(data.code.unwrap_or_default()),
            org_unit_id: Set(data.org_unit_id.unwrap_or(0)),
            // 非空设置：缺失时落 0（GetReportsToPositionId 语义）
            reports_to_position_id: Set(Some(data.reports_to_position_id.unwrap_or(0))),
            // headcount 恒置 0（对位 SetHeadcount(0)）
            headcount: Set(0),
            sort_order: Set(data.sort_order.map(|v| v as i64)),
            job_family: Set(data.job_family),
            job_grade: Set(data.job_grade),
            level: Set(data.level),
            description: Set(data.description),
            remark: Set(data.remark),
            start_at: Set(ts_to_column(data.start_at)),
            end_at: Set(ts_to_column(data.end_at)),
            created_by: Set(data.created_by),
            created_at: Set(Some(store::now())),
            ..Default::default()
        };
        if let Some(id) = data.id {
            a.id = Set(id);
        }
        if let Some(name) = data
            .status
            .and_then(enum_name!(identityv1::position::Status))
        {
            a.status = Set(name);
        }
        if let Some(name) = data.r#type.and_then(enum_name!(identityv1::position::Type)) {
            a.r#type = Set(name);
        }
        if let Some(v) = data.is_key_position {
            a.is_key_position = Set(v);
        }
        a.insert(&self.state.db).await.map_err(db_status)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn update(
        &self,
        request: Request<identityv1::UpdatePositionRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        // 不存在则创建
        if req.allow_missing.unwrap_or(false)
            && position_repo::positions_by_id(&self.state.db, req.id)
                .await
                .is_err()
        {
            let mut create_data = data;
            create_data.created_by = create_data.updated_by;
            create_data.updated_by = None;
            Self {
                state: Arc::clone(&self.state),
            }
            .create(Request::new(identityv1::CreatePositionRequest {
                data: Some(create_data),
            }))
            .await?;
            return Ok(Response::new(pbjson_types::Empty {}));
        }
        let mut a = <sys_positions::ActiveModel as std::default::Default>::default();
        if let Some(v) = data.name {
            a.name = Set(v);
        }
        if let Some(v) = data.code {
            a.code = Set(v);
        }
        if let Some(v) = data.org_unit_id {
            a.org_unit_id = Set(v);
        }
        if let Some(v) = data.reports_to_position_id {
            a.reports_to_position_id = Set(Some(v));
        }
        if let Some(v) = data.sort_order {
            a.sort_order = Set(Some(v as i64));
        }
        if let Some(name) = data
            .status
            .and_then(enum_name!(identityv1::position::Status))
        {
            a.status = Set(name);
        }
        if let Some(name) = data.r#type.and_then(enum_name!(identityv1::position::Type)) {
            a.r#type = Set(name);
        }
        if let Some(v) = data.job_family {
            a.job_family = Set(Some(v));
        }
        if let Some(v) = data.job_grade {
            a.job_grade = Set(Some(v));
        }
        if let Some(v) = data.level {
            a.level = Set(Some(v));
        }
        if let Some(v) = data.is_key_position {
            a.is_key_position = Set(v);
        }
        if let Some(v) = data.description {
            a.description = Set(Some(v));
        }
        if let Some(v) = data.remark {
            a.remark = Set(Some(v));
        }
        if data.start_at.is_some() {
            a.start_at = Set(ts_to_column(data.start_at));
        }
        if data.end_at.is_some() {
            a.end_at = Set(ts_to_column(data.end_at));
        }
        a.updated_at = Set(Some(store::now()));
        sys_positions::Entity::update_many()
            .set(a)
            .filter(sys_positions::Column::Id.eq(req.id))
            .exec(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn delete(
        &self,
        request: Request<identityv1::DeletePositionRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(identityv1::delete_position_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        position_repo::delete_positions(&self.state.db, id).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use identityv1::delete_position_request::QueryBy as DeleteBy;
    use identityv1::get_position_request::QueryBy as GetBy;
    use identityv1::position_service_server::PositionService as _;
    use identityv1::{
        CreatePositionRequest, DeletePositionRequest, GetPositionRequest, Position,
        UpdatePositionRequest,
    };
    use proto::proto::pagination::PagingRequest;

    // ── the fixtures ──────────────────────────────────────────────────

    fn position(id: i64) -> sys_positions::Model {
        sys_positions::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            sort_order: Some(1),
            remark: None,
            tenant_id: Some(3),
            status: "ON".into(),
            name: format!("position-{id}"),
            code: format!("pos-{id}"),
            org_unit_id: 21,
            reports_to_position_id: Some(0),
            description: None,
            job_family: None,
            job_grade: None,
            level: None,
            headcount: 4,
            is_key_position: false,
            r#type: "REGULAR".into(),
            start_at: None,
            end_at: None,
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
            tenant_id: Some(3),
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

    fn svc_of(state: &Arc<AppState>) -> PositionService {
        PositionService {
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

    fn ts() -> pbjson_types::Timestamp {
        pbjson_types::Timestamp {
            seconds: 1_700_000_000,
            nanos: 0,
        }
    }

    // ── the mappers ───────────────────────────────────────────────────

    #[test]
    fn position_proto_maps_the_row_with_the_fixed_discriminants() {
        let p = position_proto(position(4));
        assert_eq!(p.id, Some(4));
        assert_eq!(p.name.as_deref(), Some("position-4"));
        assert_eq!(p.code.as_deref(), Some("pos-4"));
        // headcount is a plain i64 column read as the proto's uint32.
        assert_eq!(p.headcount, Some(4));
        assert_eq!(p.sort_order, Some(1));
        assert_eq!(p.status, Some(1));
        assert_eq!(p.is_key_position, Some(false));
        assert_eq!(p.tenant_id, Some(3));
        assert!(p.created_at.is_none());
    }

    // ── list / count / get ────────────────────────────────────────────

    #[tokio::test]
    async fn list_maps_the_rows_without_an_org_unit_lookup() {
        // The mapper leaves org_unit_id unset, so a list never looks the
        // org units up — only the count and the page run.
        let state = Script::new().q([count_row(1)]).q([position(4)]).state();
        let resp = svc_of(&state)
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.total, 1);
        assert_eq!(resp.items[0].id, Some(4));
        assert_eq!(sql_log(&state.db).len(), 2);

        // The page failing answers Internal.
        let err = svc_of(&Script::new().q([count_row(1)]).q_err(db_err()).state())
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn count_reads_the_aggregate() {
        let svc = svc_of(&Script::new().q([count_row(3)]).state());
        let resp = svc
            .count(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.count, 3);
        let err = svc_of(&Script::new().q_err(db_err()).state())
            .count(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn get_requires_the_id_discriminator() {
        let req = |q: Option<GetBy>| {
            Request::new(GetPositionRequest {
                query_by: q,
                ..Default::default()
            })
        };
        let state = Script::new().q([position(4)]).state();
        let got = svc_of(&state)
            .get(req(Some(GetBy::Id(4))))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(4));
        assert_eq!(got.org_unit_name, None, "no org unit id: no lookup");
        assert_eq!(sql_log(&state.db).len(), 1);

        // The org-name binder reads the org unit behind the id.
        let state = Script::new().q([org_unit(21, "研发部")]).state();
        let mut items = vec![Position {
            org_unit_id: Some(21),
            ..Default::default()
        }];
        bind_org_unit_names(&state, &mut items).await;
        assert_eq!(items[0].org_unit_name.as_deref(), Some("研发部"));
        assert!(sql_log(&state.db)[0].contains("\"sys_org_units\""));
        // A failing lookup is best-effort.
        let bare = state_bare();
        let mut items = vec![Position {
            org_unit_id: Some(21),
            ..Default::default()
        }];
        bind_org_unit_names(&bare, &mut items).await;
        assert_eq!(items[0].org_unit_name, None);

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
            (tonic::Code::NotFound, "positions not found")
        );
        let err = svc_of(&state_bare())
            .get(req(Some(GetBy::Id(4))))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    // ── create ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn create_inserts_the_position_with_its_enum_names() {
        let svc = svc_of(&state_bare());
        let err = svc
            .create(Request::new(CreatePositionRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        let state = Script::new().q([position(4)]).state();
        svc_of(&state)
            .create(Request::new(CreatePositionRequest {
                data: Some(Position {
                    id: Some(4),
                    name: Some("工程师".into()),
                    code: Some("eng".into()),
                    org_unit_id: Some(21),
                    reports_to_position_id: Some(9),
                    status: Some(1),
                    r#type: Some(2),
                    is_key_position: Some(true),
                    start_at: Some(ts()),
                    ..Default::default()
                }),
            }))
            .await
            .unwrap();
        let stmts = statements(&state.db);
        assert_eq!(stmts.len(), 1);
        assert!(
            stmts[0].0.starts_with("INSERT INTO \"sys_positions\""),
            "{}",
            stmts[0].0
        );
        // The enum ordinals store as their names; the explicit id and the
        // reports-to id ride through.
        assert!(
            has_string(&stmts[0].1, |s| s == "ON") && has_string(&stmts[0].1, |s| s == "MANAGER"),
            "{:?}",
            stmts[0].1
        );
        assert!(
            stmts[0]
                .1
                .iter()
                .any(|v| matches!(v, sea_orm::Value::BigInt(Some(4)))),
            "{:?}",
            stmts[0].1
        );

        // Unknown enum ordinals leave the columns unset; the missing
        // reports-to id falls back to 0.
        let state = Script::new().q([position(4)]).state();
        svc_of(&state)
            .create(Request::new(CreatePositionRequest {
                data: Some(Position {
                    name: Some("x".into()),
                    status: Some(99),
                    r#type: Some(-1),
                    ..Default::default()
                }),
            }))
            .await
            .unwrap();
        let stmts = statements(&state.db);
        assert!(
            !has_string(&stmts[0].1, |s| s == "ON") && !has_string(&stmts[0].1, |s| s == "REGULAR"),
            "{:?}",
            stmts[0].1
        );
        // A failing insert surfaces as Internal.
        let err = svc
            .create(Request::new(CreatePositionRequest {
                data: Some(Position::default()),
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
            .update(Request::new(UpdatePositionRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        // allow_missing on an absent row routes to the create face.
        let state = Script::new().none().q([position(9)]).state();
        svc_of(&state)
            .update(Request::new(UpdatePositionRequest {
                id: 9,
                allow_missing: Some(true),
                data: Some(Position {
                    name: Some("新岗位".into()),
                    updated_by: Some(42),
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .unwrap();
        let stmts = statements(&state.db);
        assert_eq!(stmts.len(), 2);
        assert!(stmts[0].0.contains("\"sys_positions\""), "{}", stmts[0].0);
        assert!(
            stmts[1].0.starts_with("INSERT INTO \"sys_positions\""),
            "{}",
            stmts[1].0
        );
        // created_by takes updated_by's place on the create face.
        assert!(
            stmts[1]
                .1
                .iter()
                .any(|v| matches!(v, sea_orm::Value::BigInt(Some(42)))),
            "{:?}",
            stmts[1].1
        );

        // allow_missing on an existing row is the ordinary update; every
        // present column rides one UPDATE.
        let full = Position {
            name: Some("新岗位".into()),
            code: Some("np".into()),
            org_unit_id: Some(22),
            reports_to_position_id: Some(5),
            sort_order: Some(7),
            status: Some(0),
            r#type: Some(1),
            job_family: Some("jf".into()),
            job_grade: Some("g1".into()),
            level: Some(3),
            is_key_position: Some(true),
            description: Some("d".into()),
            remark: Some("r".into()),
            start_at: Some(ts()),
            end_at: Some(ts()),
            ..Default::default()
        };
        let state = Script::new().q([position(9)]).exec(1).state();
        svc_of(&state)
            .update(Request::new(UpdatePositionRequest {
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
            stmts[1].0.starts_with("UPDATE \"sys_positions\""),
            "{}",
            stmts[1].0
        );
        for column in [
            "\"name\" = ",
            "\"code\" = ",
            "\"org_unit_id\" = ",
            "\"reports_to_position_id\" = ",
            "\"sort_order\" = ",
            "\"status\" = ",
            "\"type\" = ",
            "\"job_family\" = ",
            "\"job_grade\" = ",
            "\"level\" = ",
            "\"is_key_position\" = ",
            "\"description\" = ",
            "\"remark\" = ",
            "\"start_at\" = ",
            "\"end_at\" = ",
            "\"updated_at\" = ",
        ] {
            assert!(
                stmts[1].0.contains(column),
                "{column:?} missing from {}",
                stmts[1].0
            );
        }
        assert!(
            has_string(&stmts[1].1, |s| s == "OFF") && has_string(&stmts[1].1, |s| s == "LEADER"),
            "{:?}",
            stmts[1].1
        );

        // Without allow_missing the row is never probed.
        let state = Script::new().exec(1).state();
        svc_of(&state)
            .update(Request::new(UpdatePositionRequest {
                id: 9,
                data: Some(Position {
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
            .update(Request::new(UpdatePositionRequest {
                id: 9,
                data: Some(Position::default()),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    // ── delete ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn delete_requires_the_id_discriminator() {
        let svc = svc_of(&state_bare());
        let err = svc
            .delete(Request::new(DeletePositionRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required")
        );
        let state = Script::new().exec(1).state();
        svc_of(&state)
            .delete(Request::new(DeletePositionRequest {
                query_by: Some(DeleteBy::Id(4)),
            }))
            .await
            .unwrap();
        assert!(
            sql_log(&state.db)[0].starts_with("DELETE FROM \"sys_positions\""),
            "the delete is a plain exec"
        );
        let err = svc
            .delete(Request::new(DeletePositionRequest {
                query_by: Some(DeleteBy::Id(4)),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
