//! The navigation item service (navigation_item_service.go).

use std::sync::Arc;

use sea_orm::{ActiveModelTrait, EntityTrait, Set};
use tonic::{Request, Response, Status};

use crate::data::navigation_item_repo;
use crate::service::navigation_service::navigation_item_proto;
use crate::service::site_service::link_type_name;
use crate::state::{bad, db_status, not_found, AppState};
use store::entities::navigation_items;
use store::paging::fetch_paged;

use proto::proto::site::service::v1 as sitev1;

// ── NavigationItem ───────────────────────────────────────────────────

pub struct NavigationItemService {
    pub state: Arc<AppState>,
}

#[async_trait::async_trait]
impl sitev1::navigation_item_service_server::NavigationItemService for NavigationItemService {
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<sitev1::ListNavigationItemResponse>, Status> {
        let (rows, total) = fetch_paged(
            &self.state.db,
            navigation_items::Entity::find(),
            &request.into_inner(),
        )
        .await
        .map_err(|e| Status::internal(e.message))?;
        Ok(Response::new(sitev1::ListNavigationItemResponse {
            items: rows.into_iter().map(navigation_item_proto).collect(),
            total: total as i64,
        }))
    }

    async fn get(
        &self,
        request: Request<sitev1::GetNavigationItemRequest>,
    ) -> Result<Response<sitev1::NavigationItem>, Status> {
        let req = request.into_inner();
        let Some(sitev1::get_navigation_item_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        let row = navigation_item_repo::navigation_items_by_id(&self.state.db, id).await?;
        Ok(Response::new(navigation_item_proto(row)))
    }

    async fn create(
        &self,
        request: Request<sitev1::CreateNavigationItemRequest>,
    ) -> Result<Response<sitev1::NavigationItem>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        let row = navigation_items::ActiveModel {
            navigation_id: Set(data.navigation_id),
            title: Set(data.title),
            description: Set(data.description),
            icon: Set(data.icon),
            url: Set(data.url),
            link_type: Set(data.link_type.and_then(link_type_name)),
            object_id: Set(data.object_id),
            sort_order: Set(data.sort_order.map(|v| v as i64)),
            is_open_new_tab: Set(data.is_open_new_tab),
            created_at: Set(Some(store::now())),
            ..Default::default()
        }
        .insert(&self.state.db)
        .await
        .map_err(db_status)?;
        Ok(Response::new(navigation_item_proto(row)))
    }

    async fn update(
        &self,
        request: Request<sitev1::UpdateNavigationItemRequest>,
    ) -> Result<Response<sitev1::NavigationItem>, Status> {
        let req = request.into_inner();
        let row = navigation_items::Entity::find_by_id(req.id)
            .one(&self.state.db)
            .await
            .map_err(db_status)?
            .ok_or_else(|| not_found("navigation item"))?;
        let mut a: navigation_items::ActiveModel = row.into();
        if let Some(data) = req.data {
            if let Some(v) = data.title {
                a.title = Set(Some(v));
            }
            if let Some(v) = data.url {
                a.url = Set(Some(v));
            }
            if let Some(v) = data.sort_order {
                a.sort_order = Set(Some(v as i64));
            }
        }
        a.updated_at = Set(Some(store::now()));
        let row = a.update(&self.state.db).await.map_err(db_status)?;
        Ok(Response::new(navigation_item_proto(row)))
    }

    async fn delete(
        &self,
        request: Request<sitev1::DeleteNavigationItemRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(sitev1::delete_navigation_item_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        navigation_item_repo::delete_navigation_items(&self.state.db, id).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use proto::proto::pagination::PagingRequest;
    use sitev1::delete_navigation_item_request::QueryBy as DeleteBy;
    use sitev1::get_navigation_item_request::QueryBy as GetBy;
    use sitev1::navigation_item_service_server::NavigationItemService as _;
    use sitev1::{
        CreateNavigationItemRequest, DeleteNavigationItemRequest, GetNavigationItemRequest,
        NavigationItem, UpdateNavigationItemRequest,
    };

    fn item(id: i64) -> navigation_items::Model {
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
            link_type: Some("URL".into()),
            navigation_id: Some(4),
            title: Some(format!("item-{id}")),
            url: Some("/about".into()),
            object_id: None,
            icon: Some("star".into()),
            description: Some("d".into()),
            is_open_new_tab: Some(false),
            is_invalid: Some(false),
            required_permission: None,
            parent_id: Some(2),
        }
    }

    fn svc_of(state: &Arc<AppState>) -> NavigationItemService {
        NavigationItemService {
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

    #[tokio::test]
    async fn list_and_get_read_the_rows() {
        let state = Script::new().q([count_row(1)]).q([item(9)]).state();
        let resp = svc_of(&state)
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!((resp.items.len(), resp.total), (1, 1));
        assert_eq!(resp.items[0].id, Some(9));
        assert_eq!(resp.items[0].link_type, Some(1), "URL");
        assert_eq!(resp.items[0].parent_id, Some(2));
        assert_eq!(sql_log(&state.db).len(), 2, "count then page");
        let err = svc_of(&Script::new().q([count_row(1)]).q_err(db_err()).state())
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);

        let req = |q: Option<GetBy>| {
            Request::new(GetNavigationItemRequest {
                query_by: q,
                ..Default::default()
            })
        };
        let state = Script::new().q([item(9)]).state();
        let got = svc_of(&state)
            .get(req(Some(GetBy::Id(9))))
            .await
            .unwrap()
            .into_inner();
        assert_eq!((got.id, got.icon.as_deref()), (Some(9), Some("star")));
        assert!(sql_log(&state.db)[0].contains(r#""navigation_items"."id" = $1"#));
        let err = svc_of(&state_bare()).get(req(None)).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required")
        );
        let err = svc_of(&Script::new().none().state())
            .get(req(Some(GetBy::Id(9))))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "navigation items not found")
        );
        let err = svc_of(&state_bare())
            .get(req(Some(GetBy::Id(9))))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn create_inserts_the_item_with_its_link_type_name() {
        let svc = svc_of(&state_bare());
        let err = svc
            .create(Request::new(CreateNavigationItemRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        let state = Script::new().q([item(9)]).state();
        let created = svc_of(&state)
            .create(Request::new(CreateNavigationItemRequest {
                data: Some(NavigationItem {
                    navigation_id: Some(4),
                    title: Some("关于".into()),
                    url: Some("/about".into()),
                    link_type: Some(3),
                    object_id: Some(7),
                    sort_order: Some(5),
                    is_open_new_tab: Some(true),
                    ..Default::default()
                }),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(created.id, Some(9));
        let stmts = statements(&state.db);
        assert_eq!(stmts.len(), 1);
        assert!(
            stmts[0].0.starts_with("INSERT INTO \"navigation_items\""),
            "{}",
            stmts[0].0
        );
        assert!(has_string(&stmts[0].1, |s| s == "POST"), "{:?}", stmts[0].1);
        // An ordinal without a name (LINK_TYPE_EXTERNAL) stays unset.
        let state = Script::new().q([item(9)]).state();
        svc_of(&state)
            .create(Request::new(CreateNavigationItemRequest {
                data: Some(NavigationItem {
                    title: Some("外链".into()),
                    link_type: Some(5),
                    ..Default::default()
                }),
            }))
            .await
            .unwrap();
        let stmts = statements(&state.db);
        assert!(
            !has_string(&stmts[0].1, |s| s == "EXTERNAL")
                && !has_string(&stmts[0].1, |s| s == "URL"),
            "{:?}",
            stmts[0].1
        );
        // A failing insert surfaces as Internal.
        let err = svc
            .create(Request::new(CreateNavigationItemRequest {
                data: Some(NavigationItem::default()),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn update_patches_the_title_the_url_and_the_order() {
        let svc = svc_of(&Script::new().none().state());
        let err = svc
            .update(Request::new(UpdateNavigationItemRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "navigation item"),
        );

        let state = Script::new().q([item(9)]).q([item(9)]).state();
        let updated = svc_of(&state)
            .update(Request::new(UpdateNavigationItemRequest {
                id: 9,
                data: Some(NavigationItem {
                    title: Some("新标题".into()),
                    url: Some("/new".into()),
                    sort_order: Some(8),
                    icon: Some("ignored".into()),
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(updated.id, Some(9));
        let stmts = statements(&state.db);
        assert_eq!(stmts.len(), 2);
        assert!(
            stmts[1].0.starts_with("UPDATE \"navigation_items\""),
            "{}",
            stmts[1].0
        );
        for column in [
            "\"title\" = ",
            "\"url\" = ",
            "\"sort_order\" = ",
            "\"updated_at\" = ",
        ] {
            assert!(
                stmts[1].0.contains(column),
                "{column:?} missing from {}",
                stmts[1].0
            );
        }
        // Only those three are patchable.
        assert!(!stmts[1].0.contains("\"icon\" = "), "{}", stmts[1].0);
        // No data: the timestamp-only write.
        let state = Script::new().q([item(9)]).q([item(9)]).state();
        svc_of(&state)
            .update(Request::new(UpdateNavigationItemRequest {
                id: 9,
                ..Default::default()
            }))
            .await
            .unwrap();
        assert_eq!(sql_log(&state.db).len(), 2);
        // A failing write surfaces as Internal.
        let state = Script::new().q([item(9)]).state();
        let err = svc_of(&state)
            .update(Request::new(UpdateNavigationItemRequest {
                id: 9,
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
            .delete(Request::new(DeleteNavigationItemRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required"),
        );
        let state = Script::new().exec(1).state();
        svc_of(&state)
            .delete(Request::new(DeleteNavigationItemRequest {
                query_by: Some(DeleteBy::Id(9)),
            }))
            .await
            .unwrap();
        assert!(
            sql_log(&state.db)[0].starts_with("DELETE FROM \"navigation_items\""),
            "the delete is a plain exec"
        );
        let err = svc
            .delete(Request::new(DeleteNavigationItemRequest {
                query_by: Some(DeleteBy::Id(9)),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
