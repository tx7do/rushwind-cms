//! The navigation service (navigation_service.go).

use std::sync::Arc;

use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use tonic::{Request, Response, Status};

use crate::data::navigation_repo;
use crate::service::site_service::{link_type_name, link_type_num, location_name, location_num};
use crate::state::{bad, db_status, not_found, ts_to_proto, AppState};
use store::entities::{navigation_items, navigations};
use store::paging::fetch_paged;

use proto::proto::site::service::v1 as sitev1;

// ── Navigation ───────────────────────────────────────────────────────

pub(crate) fn navigation_item_proto(r: navigation_items::Model) -> sitev1::NavigationItem {
    sitev1::NavigationItem {
        id: Some(r.id),
        navigation_id: r.navigation_id,
        title: r.title,
        description: r.description,
        icon: r.icon,
        url: r.url,
        link_type: r.link_type.as_deref().and_then(link_type_num),
        object_id: r.object_id,
        sort_order: r.sort_order.map(|v| v as u32),
        is_open_new_tab: r.is_open_new_tab,
        is_invalid: r.is_invalid,
        parent_id: r.parent_id,
        created_at: r.created_at.and_then(ts_to_proto),
        updated_at: r.updated_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

fn navigation_proto(
    r: navigations::Model,
    items: Vec<navigation_items::Model>,
) -> sitev1::Navigation {
    sitev1::Navigation {
        id: Some(r.id),
        name: r.name,
        location: r.location.as_deref().and_then(location_num),
        locale: r.locale,
        is_active: r.is_active,
        items: items.into_iter().map(navigation_item_proto).collect(),
        created_at: r.created_at.and_then(ts_to_proto),
        updated_at: r.updated_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

async fn navigation_items_of(
    db: &sea_orm::DatabaseConnection,
    navigation_id: i64,
) -> Result<Vec<navigation_items::Model>, Status> {
    navigation_items::Entity::find()
        .filter(navigation_items::Column::NavigationId.eq(navigation_id))
        .all(db)
        .await
        .map_err(db_status)
}

pub struct NavigationService {
    pub state: Arc<AppState>,
}

#[async_trait::async_trait]
impl sitev1::navigation_service_server::NavigationService for NavigationService {
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<sitev1::ListNavigationResponse>, Status> {
        let (rows, total) = fetch_paged(
            &self.state.db,
            navigations::Entity::find(),
            &request.into_inner(),
        )
        .await
        .map_err(|e| Status::internal(e.message))?;
        let mut items = Vec::with_capacity(rows.len());
        for r in rows {
            let children = navigation_items_of(&self.state.db, r.id).await?;
            items.push(navigation_proto(r, children));
        }
        Ok(Response::new(sitev1::ListNavigationResponse {
            items,
            total: total as i64,
        }))
    }

    async fn get(
        &self,
        request: Request<sitev1::GetNavigationRequest>,
    ) -> Result<Response<sitev1::Navigation>, Status> {
        let req = request.into_inner();
        let Some(sitev1::get_navigation_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        let row = navigation_repo::navigations_by_id(&self.state.db, id).await?;
        let children = navigation_items_of(&self.state.db, row.id).await?;
        Ok(Response::new(navigation_proto(row, children)))
    }

    async fn create(
        &self,
        request: Request<sitev1::CreateNavigationRequest>,
    ) -> Result<Response<sitev1::Navigation>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        let now = store::now();
        let row = navigations::ActiveModel {
            name: Set(Some(data.name.clone().unwrap_or_default())),
            location: Set(data.location.and_then(location_name)),
            locale: Set(data.locale),
            is_active: Set(data.is_active),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            ..Default::default()
        }
        .insert(&self.state.db)
        .await
        .map_err(db_status)?;
        for item in data.items {
            navigation_items::ActiveModel {
                navigation_id: Set(Some(row.id)),
                title: Set(item.title),
                description: Set(item.description),
                icon: Set(item.icon),
                url: Set(item.url),
                link_type: Set(item.link_type.and_then(link_type_name)),
                object_id: Set(item.object_id),
                sort_order: Set(item.sort_order.map(|v| v as i64)),
                is_open_new_tab: Set(item.is_open_new_tab),
                created_at: Set(Some(now)),
                ..Default::default()
            }
            .insert(&self.state.db)
            .await
            .map_err(db_status)?;
        }
        let children = navigation_items_of(&self.state.db, row.id).await?;
        Ok(Response::new(navigation_proto(row, children)))
    }

    async fn update(
        &self,
        request: Request<sitev1::UpdateNavigationRequest>,
    ) -> Result<Response<sitev1::Navigation>, Status> {
        let req = request.into_inner();
        let row = navigations::Entity::find_by_id(req.id)
            .one(&self.state.db)
            .await
            .map_err(db_status)?
            .ok_or_else(|| not_found("navigation"))?;
        let mut a: navigations::ActiveModel = row.into();
        if let Some(data) = req.data {
            if let Some(v) = data.name {
                a.name = Set(Some(v));
            }
            if let Some(v) = data.is_active {
                a.is_active = Set(Some(v));
            }
        }
        a.updated_at = Set(Some(store::now()));
        let row = a.update(&self.state.db).await.map_err(db_status)?;
        let children = navigation_items_of(&self.state.db, row.id).await?;
        Ok(Response::new(navigation_proto(row, children)))
    }

    async fn delete(
        &self,
        request: Request<sitev1::DeleteNavigationRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(sitev1::delete_navigation_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        navigation_repo::delete_navigations(&self.state.db, id).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use proto::proto::pagination::PagingRequest;
    use sitev1::delete_navigation_request::QueryBy as DeleteBy;
    use sitev1::get_navigation_request::QueryBy as GetBy;
    use sitev1::navigation_service_server::NavigationService as _;
    use sitev1::{
        CreateNavigationRequest, DeleteNavigationRequest, GetNavigationRequest, Navigation,
        NavigationItem, UpdateNavigationRequest,
    };

    fn navigation(id: i64) -> navigations::Model {
        navigations::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            tenant_id: None,
            name: Some(format!("nav-{id}")),
            location: Some("HEADER".into()),
            locale: Some("zh-CN".into()),
            is_active: Some(true),
        }
    }

    fn item(id: i64, navigation_id: i64) -> navigation_items::Model {
        navigation_items::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            sort_order: Some(2),
            tenant_id: None,
            link_type: Some("PAGE".into()),
            navigation_id: Some(navigation_id),
            title: Some(format!("item-{id}")),
            url: Some("/about".into()),
            object_id: Some(3),
            icon: None,
            description: None,
            is_open_new_tab: Some(true),
            is_invalid: Some(false),
            required_permission: None,
            parent_id: None,
        }
    }

    fn svc_of(state: &Arc<AppState>) -> NavigationService {
        NavigationService {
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

    // ── the mappers ───────────────────────────────────────────────────

    #[test]
    fn navigation_item_proto_reads_the_link_type_names() {
        let p = navigation_item_proto(item(9, 4));
        assert_eq!(p.id, Some(9));
        assert_eq!(p.navigation_id, Some(4));
        assert_eq!(p.title.as_deref(), Some("item-9"));
        assert_eq!(p.link_type, Some(2), "PAGE reads as its ordinal");
        assert_eq!(p.sort_order, Some(2));
        assert_eq!(p.is_open_new_tab, Some(true));
        assert_eq!(p.is_invalid, Some(false));
        assert!(p.created_at.is_none());
        // Unknown names read as absent.
        for link_type in [Some("weird".to_string()), None] {
            assert_eq!(
                navigation_item_proto(navigation_items::Model {
                    link_type: link_type.clone(),
                    ..item(9, 4)
                })
                .link_type,
                None,
                "{link_type:?}"
            );
        }
    }

    // ── list / get ────────────────────────────────────────────────────

    #[tokio::test]
    async fn list_joins_the_items_per_navigation() {
        let state = Script::new()
            .q([count_row(2)])
            .q([navigation(4), navigation(5)])
            .q([item(9, 4), item(10, 4)])
            .none()
            .state();
        let resp = svc_of(&state)
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.total, 2);
        assert_eq!(resp.items[0].name.as_deref(), Some("nav-4"));
        assert_eq!(resp.items[0].location, Some(1), "HEADER");
        assert_eq!(resp.items[0].items.len(), 2);
        assert_eq!(resp.items[0].items[0].link_type, Some(2));
        assert!(resp.items[1].items.is_empty());
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 4, "count, page, then the items per row");
        assert!(log[2].contains("\"navigation_items\""), "{}", log[2]);
        // An items batch failing answers Internal.
        let err = svc_of(
            &Script::new()
                .q([count_row(1)])
                .q([navigation(4)])
                .q_err(db_err())
                .state(),
        )
        .list(Request::new(PagingRequest::default()))
        .await
        .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
        // The page failing answers Internal.
        let err = svc_of(&Script::new().q([count_row(1)]).q_err(db_err()).state())
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn get_loads_the_navigation_with_its_items() {
        let req = |q: Option<GetBy>| {
            Request::new(GetNavigationRequest {
                query_by: q,
                ..Default::default()
            })
        };
        let state = Script::new().q([navigation(4)]).q([item(9, 4)]).state();
        let got = svc_of(&state)
            .get(req(Some(GetBy::Id(4))))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(4));
        assert_eq!(got.items.len(), 1);
        assert_eq!(got.items[0].id, Some(9));
        assert_eq!(sql_log(&state.db).len(), 2);
        // Only the id discriminator is honoured.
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
            (tonic::Code::NotFound, "navigations not found")
        );
        // The items batch failing answers Internal too.
        let state = Script::new().q([navigation(4)]).state();
        let err = svc_of(&state)
            .get(req(Some(GetBy::Id(4))))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    // ── create ────────────────────────────────────────────────────────

    #[tokio::test]
    async fn create_writes_the_navigation_then_each_item() {
        let svc = svc_of(&state_bare());
        let err = svc
            .create(Request::new(CreateNavigationRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        // The location and link types map onto their stored names; an
        // ordinal without a name (MOBILE) stays unset.
        let state = Script::new()
            .q([navigation(4)])
            .q([item(9, 4)])
            .q([item(10, 4)])
            .q([item(9, 4)])
            .state();
        let created = svc_of(&state)
            .create(Request::new(CreateNavigationRequest {
                data: Some(Navigation {
                    name: Some("主导航".into()),
                    location: Some(1),
                    locale: Some("zh-CN".into()),
                    is_active: Some(true),
                    items: vec![
                        NavigationItem {
                            title: Some("关于".into()),
                            url: Some("/about".into()),
                            link_type: Some(2),
                            sort_order: Some(5),
                            is_open_new_tab: Some(true),
                            ..Default::default()
                        },
                        NavigationItem {
                            title: Some("外链".into()),
                            link_type: Some(4),
                            ..Default::default()
                        },
                    ],
                    ..Default::default()
                }),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(created.id, Some(4));
        assert_eq!(created.items.len(), 1, "the items reload from the store");
        // The row, the two items, then the reload.
        let stmts = statements(&state.db);
        assert_eq!(stmts.len(), 4);
        assert!(
            stmts[0].0.starts_with("INSERT INTO \"navigations\""),
            "{}",
            stmts[0].0
        );
        assert!(
            has_string(&stmts[0].1, |s| s == "HEADER"),
            "{:?}",
            stmts[0].1
        );
        assert!(
            stmts[1].0.starts_with("INSERT INTO \"navigation_items\""),
            "{}",
            stmts[1].0
        );
        assert!(has_string(&stmts[1].1, |s| s == "PAGE"), "{:?}", stmts[1].1);
        assert!(
            stmts[2].0.starts_with("INSERT INTO \"navigation_items\""),
            "{}",
            stmts[2].0
        );
        assert!(
            has_string(&stmts[2].1, |s| s == "CATEGORY"),
            "{:?}",
            stmts[2].1
        );
        assert!(stmts[3].0.contains("\"navigation_items\""), "the reload");

        // A navigation without items writes the one row.
        let state = Script::new().q([navigation(4)]).none().state();
        svc_of(&state)
            .create(Request::new(CreateNavigationRequest {
                data: Some(Navigation {
                    name: Some("页脚".into()),
                    location: Some(4),
                    ..Default::default()
                }),
            }))
            .await
            .unwrap();
        let stmts = statements(&state.db);
        assert_eq!(stmts.len(), 2);
        assert!(
            !has_string(&stmts[0].1, |s| s == "HEADER"),
            "an unmapped location stays unset: {:?}",
            stmts[0].1
        );
        // An item insert failing surfaces as Internal.
        let state = Script::new().q([navigation(4)]).state();
        let err = svc_of(&state)
            .create(Request::new(CreateNavigationRequest {
                data: Some(Navigation {
                    items: vec![NavigationItem::default()],
                    ..Default::default()
                }),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
        let err = svc
            .create(Request::new(CreateNavigationRequest {
                data: Some(Navigation::default()),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    // ── update / delete ───────────────────────────────────────────────

    #[tokio::test]
    async fn update_patches_the_navigation_and_reloads_its_items() {
        let svc = svc_of(&Script::new().none().state());
        let err = svc
            .update(Request::new(UpdateNavigationRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "navigation"),
        );

        let state = Script::new()
            .q([navigation(4)])
            .q([navigation(4)])
            .q([item(9, 4)])
            .state();
        let updated = svc_of(&state)
            .update(Request::new(UpdateNavigationRequest {
                id: 4,
                data: Some(Navigation {
                    name: Some("新导航".into()),
                    is_active: Some(false),
                    // The location is not patchable.
                    location: Some(2),
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(updated.id, Some(4));
        assert_eq!(updated.items.len(), 1);
        let stmts = statements(&state.db);
        assert_eq!(stmts.len(), 3);
        assert!(
            stmts[1].0.starts_with("UPDATE \"navigations\""),
            "{}",
            stmts[1].0
        );
        for column in ["\"name\" = ", "\"is_active\" = ", "\"updated_at\" = "] {
            assert!(
                stmts[1].0.contains(column),
                "{column:?} missing from {}",
                stmts[1].0
            );
        }
        assert!(!stmts[1].0.contains("\"location\" = "), "{}", stmts[1].0);
        // No data: the timestamp-only write, then the items reload.
        let state = Script::new()
            .q([navigation(4)])
            .q([navigation(4)])
            .none()
            .state();
        svc_of(&state)
            .update(Request::new(UpdateNavigationRequest {
                id: 4,
                ..Default::default()
            }))
            .await
            .unwrap();
        assert_eq!(sql_log(&state.db).len(), 3);
        // A failing write, or a failing items reload, surfaces as Internal.
        let state = Script::new().q([navigation(4)]).state();
        let err = svc_of(&state)
            .update(Request::new(UpdateNavigationRequest {
                id: 4,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
        let state = Script::new().q([navigation(4)]).q([navigation(4)]).state();
        let err = svc_of(&state)
            .update(Request::new(UpdateNavigationRequest {
                id: 4,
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
            .delete(Request::new(DeleteNavigationRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required"),
        );
        let state = Script::new().exec(1).state();
        svc_of(&state)
            .delete(Request::new(DeleteNavigationRequest {
                query_by: Some(DeleteBy::Id(4)),
            }))
            .await
            .unwrap();
        assert!(
            sql_log(&state.db)[0].starts_with("DELETE FROM \"navigations\""),
            "the delete is a plain exec"
        );
        let err = svc
            .delete(Request::new(DeleteNavigationRequest {
                query_by: Some(DeleteBy::Id(4)),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
