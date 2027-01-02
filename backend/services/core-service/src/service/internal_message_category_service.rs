//! The internal-message category face — the taxonomy CRUD the
//! message flow sorts under; the acyclicity guard keeps the parent
//! chain a tree.
use std::sync::Arc;

use sea_orm::{
    ActiveModelTrait, ColumnTrait, ConnectionTrait, EntityTrait, PaginatorTrait, QueryFilter, Set,
};
use tonic::{Request, Response, Status};

use crate::state::{bad, db_status, ts_to_proto, AppState};
use store::entities::internal_message_categories;
use store::paging::fetch_paged;

use proto::proto::internal_message::service::v1 as imv1;

fn internal_message_category_proto(
    r: internal_message_categories::Model,
) -> imv1::InternalMessageCategory {
    imv1::InternalMessageCategory {
        id: Some(r.id),
        name: r.name,
        code: r.code,
        icon_url: r.icon_url,
        sort_order: r.sort_order.map(|v| v as u32),
        is_enabled: r.is_enabled,
        parent_id: r.parent_id,
        depth: r.depth,
        path: r.path,
        tenant_id: r.tenant_id,
        created_by: r.created_by,
        updated_by: r.updated_by,
        created_at: r.created_at.and_then(ts_to_proto),
        updated_at: r.updated_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

/// 沿 parent 链上溯校验 parentId 不构成环（对位 ensureParentAcyclic）。
async fn ensure_parent_acyclic(
    db: &impl ConnectionTrait,
    self_id: i64,
    parent_id: i64,
) -> Result<(), Status> {
    if parent_id == 0 {
        return Ok(());
    }
    if parent_id == self_id {
        return Err(bad("parent cannot be itself"));
    }
    let mut current = parent_id;
    while current != 0 {
        let row = internal_message_categories::Entity::find_by_id(current)
            .one(db)
            .await
            .map_err(db_status)?;
        let Some(row) = row else {
            // 父节点不存在，交由外键约束兜底
            return Ok(());
        };
        match row.parent_id {
            Some(pid) if pid == self_id => {
                return Err(bad("parent cannot be itself or its descendant"));
            }
            Some(pid) => current = pid,
            None => return Ok(()),
        }
    }
    Ok(())
}

pub struct InternalMessageCategoryService {
    pub state: Arc<AppState>,
}

#[async_trait::async_trait]
impl imv1::internal_message_category_service_server::InternalMessageCategoryService
    for InternalMessageCategoryService
{
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<imv1::ListInternalMessageCategoryResponse>, Status> {
        let (rows, total) = fetch_paged(
            &self.state.db,
            internal_message_categories::Entity::find(),
            &request.into_inner(),
        )
        .await
        .map_err(|e| Status::internal(e.message))?;
        Ok(Response::new(imv1::ListInternalMessageCategoryResponse {
            items: rows
                .into_iter()
                .map(internal_message_category_proto)
                .collect(),
            total: total as i64,
        }))
    }

    async fn count(
        &self,
        _request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<imv1::CountInternalMessageCategoryResponse>, Status> {
        let total = internal_message_categories::Entity::find()
            .count(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(imv1::CountInternalMessageCategoryResponse {
            count: total as i64,
        }))
    }

    async fn get(
        &self,
        request: Request<imv1::GetInternalMessageCategoryRequest>,
    ) -> Result<Response<imv1::InternalMessageCategory>, Status> {
        let req = request.into_inner();
        let Some(imv1::get_internal_message_category_request::QueryBy::Id(id)) = req.query_by
        else {
            return Err(bad("query_by required"));
        };
        let row =
            internal_message_category_repo::internal_message_categories_by_id(&self.state.db, id)
                .await?;
        Ok(Response::new(internal_message_category_proto(row)))
    }

    async fn create(
        &self,
        request: Request<imv1::CreateInternalMessageCategoryRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        ensure_parent_acyclic(
            &self.state.db,
            data.id.unwrap_or(0),
            data.parent_id.unwrap_or(0),
        )
        .await?;
        let mut a = internal_message_categories::ActiveModel {
            tenant_id: Set(data.tenant_id),
            name: Set(data.name),
            code: Set(data.code),
            icon_url: Set(data.icon_url),
            sort_order: Set(data.sort_order.map(|v| v as i64)),
            is_enabled: Set(data.is_enabled),
            parent_id: Set(data.parent_id),
            depth: Set(data.depth),
            path: Set(data.path),
            created_by: Set(data.created_by),
            created_at: Set(Some(store::now())),
            ..Default::default()
        };
        if let Some(id) = data.id {
            a.id = Set(id);
        }
        a.insert(&self.state.db).await.map_err(db_status)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn update(
        &self,
        request: Request<imv1::UpdateInternalMessageCategoryRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        // 不存在则创建
        if req.allow_missing.unwrap_or(false)
            && internal_message_category_repo::internal_message_categories_by_id(
                &self.state.db,
                req.id,
            )
            .await
            .is_err()
        {
            let mut create_data = data;
            create_data.created_by = create_data.updated_by;
            create_data.updated_by = None;
            Self {
                state: Arc::clone(&self.state),
            }
            .create(Request::new(imv1::CreateInternalMessageCategoryRequest {
                data: Some(create_data),
            }))
            .await?;
            return Ok(Response::new(pbjson_types::Empty {}));
        }
        // 变更 parentId 时校验不成环
        if let Some(parent_id) = data.parent_id {
            ensure_parent_acyclic(&self.state.db, req.id, parent_id).await?;
        }
        let mut a = <internal_message_categories::ActiveModel as std::default::Default>::default();
        if let Some(v) = data.name {
            a.name = Set(Some(v));
        }
        if let Some(v) = data.code {
            a.code = Set(Some(v));
        }
        if let Some(v) = data.icon_url {
            a.icon_url = Set(Some(v));
        }
        if let Some(v) = data.sort_order {
            a.sort_order = Set(Some(v as i64));
        }
        if let Some(v) = data.is_enabled {
            a.is_enabled = Set(Some(v));
        }
        if let Some(v) = data.parent_id {
            a.parent_id = Set(Some(v));
        }
        if let Some(v) = data.depth {
            a.depth = Set(Some(v));
        }
        if let Some(v) = data.path {
            a.path = Set(Some(v));
        }
        a.updated_at = Set(Some(store::now()));
        internal_message_categories::Entity::update_many()
            .set(a)
            .filter(internal_message_categories::Column::Id.eq(req.id))
            .exec(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn delete(
        &self,
        request: Request<imv1::DeleteInternalMessageCategoryRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(imv1::delete_internal_message_category_request::QueryBy::Id(id)) = req.query_by
        else {
            return Err(bad("query_by required"));
        };
        // 级联删除全部子孙节点
        let mut ids = internal_message_category_repo::internal_message_category_descendant_ids(
            &self.state.db,
            id,
        )
        .await?;
        ids.push(id);
        internal_message_categories::Entity::delete_many()
            .filter(internal_message_categories::Column::Id.is_in(ids))
            .exec(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }
}
use crate::data::internal_message_category_repo;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use proto::proto::internal_message::service::v1::internal_message_category_service_server::InternalMessageCategoryService as _;
    use proto::proto::internal_message::service::v1::{
        CreateInternalMessageCategoryRequest, DeleteInternalMessageCategoryRequest,
        GetInternalMessageCategoryRequest, InternalMessageCategory,
        UpdateInternalMessageCategoryRequest,
    };
    use proto::proto::pagination::PagingRequest;
    use std::sync::Arc;

    fn cat_row(id: i64, parent: Option<i64>) -> internal_message_categories::Model {
        internal_message_categories::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            is_enabled: Some(true),
            sort_order: Some(1),
            path: None,
            remark: None,
            tenant_id: Some(0),
            name: Some(format!("c{id}")),
            code: None,
            icon_url: None,
            depth: Some(0),
            parent_id: parent,
        }
    }

    fn cat_data() -> Option<InternalMessageCategory> {
        Some(InternalMessageCategory {
            name: Some("公告".into()),
            code: Some("notice".into()),
            sort_order: Some(2),
            is_enabled: Some(true),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn ensure_parent_acyclic_walks_the_parent_chain() {
        // A zero parent is always fine (no query at all).
        let state = Script::new().state();
        ensure_parent_acyclic(&state.db, 1, 0).await.unwrap();
        assert!(sql_log(&state.db).is_empty());
        // Self-parent is refused before any query.
        let err = ensure_parent_acyclic(&state.db, 1, 1).await.unwrap_err();
        assert_eq!(err.message(), "parent cannot be itself");

        // A missing parent defers to the foreign key.
        let state = Script::new().none().state();
        ensure_parent_acyclic(&state.db, 1, 5).await.unwrap();

        // A direct cycle: the parent's parent is the self id.
        let state = Script::new().q([cat_row(5, Some(1))]).state();
        let err = ensure_parent_acyclic(&state.db, 1, 5).await.unwrap_err();
        assert_eq!(err.message(), "parent cannot be itself or its descendant");

        // A deep cycle two hops up.
        let state = Script::new()
            .q([cat_row(5, Some(6))])
            .q([cat_row(6, Some(1))])
            .state();
        let err = ensure_parent_acyclic(&state.db, 1, 5).await.unwrap_err();
        assert_eq!(err.message(), "parent cannot be itself or its descendant");

        // A chain that reaches a root terminates clean.
        let state = Script::new()
            .q([cat_row(5, Some(6))])
            .q([cat_row(6, None)])
            .state();
        ensure_parent_acyclic(&state.db, 1, 5).await.unwrap();
    }

    #[tokio::test]
    async fn list_maps_the_paged_rows_and_their_total() {
        let state = Script::new()
            .q([count_row(1)])
            .q([cat_row(1, None)])
            .state();
        let svc = InternalMessageCategoryService {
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
        assert_eq!(item.name.as_deref(), Some("c1"));
        assert_eq!(item.sort_order, Some(1));
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[0].contains("COUNT(*)"), "{}", log[0]);
        // The page query failing answers Internal.
        let svc = InternalMessageCategoryService {
            state: Script::new().q_err(db_err()).state(),
        };
        let err = svc
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn count_reads_the_aggregate() {
        let svc = InternalMessageCategoryService {
            state: Script::new().q([count_row(5)]).state(),
        };
        let resp = svc
            .count(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.count, 5);
        let svc = InternalMessageCategoryService {
            state: Script::new().q_err(db_err()).state(),
        };
        let err = svc
            .count(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn get_resolves_only_by_id() {
        let req = |q: Option<imv1::get_internal_message_category_request::QueryBy>| {
            Request::new(GetInternalMessageCategoryRequest {
                query_by: q,
                ..Default::default()
            })
        };
        let svc = InternalMessageCategoryService {
            state: Script::new().q([cat_row(2, None)]).state(),
        };
        let got = svc
            .get(req(Some(
                imv1::get_internal_message_category_request::QueryBy::Id(2),
            )))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(2));

        let svc = InternalMessageCategoryService {
            state: state_bare(),
        };
        let err = svc.get(req(None)).await.unwrap_err();
        assert_eq!(err.message(), "query_by required");
        let svc = InternalMessageCategoryService {
            state: Script::new().none().state(),
        };
        let err = svc
            .get(req(Some(
                imv1::get_internal_message_category_request::QueryBy::Id(9),
            )))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn create_guards_the_parent_then_inserts() {
        let svc = InternalMessageCategoryService {
            state: state_bare(),
        };
        let err = svc
            .create(Request::new(CreateInternalMessageCategoryRequest {
                data: None,
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");
        // Self-parent: refused before any query.
        let err = svc
            .create(Request::new(CreateInternalMessageCategoryRequest {
                data: Some(InternalMessageCategory {
                    id: Some(3),
                    parent_id: Some(3),
                    ..cat_data().unwrap()
                }),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "parent cannot be itself");

        // A zero parent inserts straight through RETURNING.
        let state = Script::new().q([cat_row(4, None)]).state();
        let svc = InternalMessageCategoryService {
            state: Arc::clone(&state),
        };
        svc.create(Request::new(CreateInternalMessageCategoryRequest {
            data: cat_data(),
        }))
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 1);
        assert!(
            log[0].starts_with("INSERT INTO \"internal_message_categories\""),
            "{}",
            log[0]
        );

        // The acyclicity lookup failing surfaces as Internal.
        let svc = InternalMessageCategoryService {
            state: state_bare(),
        };
        let err = svc
            .create(Request::new(CreateInternalMessageCategoryRequest {
                data: Some(InternalMessageCategory {
                    parent_id: Some(5),
                    ..cat_data().unwrap()
                }),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn update_follows_allow_missing_and_guards_the_parent() {
        let svc = InternalMessageCategoryService {
            state: state_bare(),
        };
        let err = svc
            .update(Request::new(UpdateInternalMessageCategoryRequest {
                id: 1,
                data: None,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        let update = |allow_missing: bool, parent: Option<i64>| {
            Request::new(UpdateInternalMessageCategoryRequest {
                id: 1,
                allow_missing: Some(allow_missing),
                data: Some(InternalMessageCategory {
                    name: Some("改名".into()),
                    parent_id: parent,
                    ..Default::default()
                }),
                ..Default::default()
            })
        };
        // Missing with the switch: the create fallback (created_by swaps
        // in updated_by's value).
        let state = Script::new().none().q([cat_row(3, None)]).state();
        let svc = InternalMessageCategoryService {
            state: Arc::clone(&state),
        };
        svc.update(update(true, None)).await.unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(
            log[1].starts_with("INSERT INTO \"internal_message_categories\""),
            "{}",
            log[1]
        );

        // Present with the switch: the plain bulk update.
        let state = Script::new().q([cat_row(1, None)]).exec(1).state();
        let svc = InternalMessageCategoryService {
            state: Arc::clone(&state),
        };
        svc.update(update(true, None)).await.unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(
            log[1].starts_with("UPDATE \"internal_message_categories\""),
            "{}",
            log[1]
        );

        // A parent change walks the chain; a clean chain updates.
        let state = Script::new().q([cat_row(5, None)]).exec(1).state();
        let svc = InternalMessageCategoryService {
            state: Arc::clone(&state),
        };
        svc.update(update(false, Some(5))).await.unwrap();

        // A cycle is refused before the write.
        let state = Script::new().q([cat_row(5, Some(1))]).state();
        let svc = InternalMessageCategoryService {
            state: Arc::clone(&state),
        };
        let err = svc.update(update(false, Some(5))).await.unwrap_err();
        assert_eq!(err.message(), "parent cannot be itself or its descendant");

        // The bulk update failing surfaces as Internal.
        let svc = InternalMessageCategoryService {
            state: state_bare(),
        };
        let err = svc.update(update(false, None)).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn delete_sweeps_the_whole_subtree() {
        let svc = InternalMessageCategoryService {
            state: state_bare(),
        };
        let err = svc
            .delete(Request::new(DeleteInternalMessageCategoryRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "query_by required");

        // The BFS loads the children (1 query), then the leaf level
        // misses, then the ids + the root delete together.
        let state = Script::new()
            .q([cat_row(2, Some(1)), cat_row(3, Some(1))])
            .none()
            .exec(3)
            .state();
        let svc = InternalMessageCategoryService {
            state: Arc::clone(&state),
        };
        svc.delete(Request::new(DeleteInternalMessageCategoryRequest {
            query_by: Some(imv1::delete_internal_message_category_request::QueryBy::Id(
                1,
            )),
        }))
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 3);
        assert!(log[0].contains("\"parent_id\""), "{}", log[0]);
        assert!(
            log[2].starts_with("DELETE FROM \"internal_message_categories\""),
            "{}",
            log[2]
        );

        // The BFS failing surfaces as Internal.
        let svc = InternalMessageCategoryService {
            state: state_bare(),
        };
        let err = svc
            .delete(Request::new(DeleteInternalMessageCategoryRequest {
                query_by: Some(imv1::delete_internal_message_category_request::QueryBy::Id(
                    1,
                )),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
