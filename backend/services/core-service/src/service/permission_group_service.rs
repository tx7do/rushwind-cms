//! The permission-group service (permission_group_service.go).

use std::sync::Arc;

use sea_orm::{ActiveModelTrait, EntityTrait, PaginatorTrait, Set};
use tonic::{Request, Response, Status};

use crate::state::{bad, db_status, not_found, ts_to_proto, AppState};
use proto::proto::permission::service::v1 as permissionv1;
use store::entities::sys_permission_groups;
use store::paging::fetch_paged;

// ── PermissionGroup ──────────────────────────────────────────────────

fn group_proto(r: sys_permission_groups::Model) -> permissionv1::PermissionGroup {
    permissionv1::PermissionGroup {
        id: Some(r.id),
        name: Some(r.name),
        path: r.path,
        module: r.module,
        sort_order: r.sort_order.map(|v| v as u32),
        status: Some(1),
        description: r.description,
        parent_id: r.parent_id,
        created_at: r.created_at.and_then(ts_to_proto),
        updated_at: r.updated_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

pub struct PermissionGroupService {
    pub state: Arc<AppState>,
}

#[async_trait::async_trait]
impl permissionv1::permission_group_service_server::PermissionGroupService
    for PermissionGroupService
{
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<permissionv1::ListPermissionGroupResponse>, Status> {
        let (rows, total) = fetch_paged(
            &self.state.db,
            sys_permission_groups::Entity::find(),
            &request.into_inner(),
        )
        .await
        .map_err(|e| Status::internal(e.message))?;
        Ok(Response::new(permissionv1::ListPermissionGroupResponse {
            items: rows.into_iter().map(group_proto).collect(),
            total: total as i64,
        }))
    }

    async fn count(
        &self,
        _request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<permissionv1::CountPermissionGroupResponse>, Status> {
        let total = sys_permission_groups::Entity::find()
            .count(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(permissionv1::CountPermissionGroupResponse {
            count: total as i64,
        }))
    }

    async fn get(
        &self,
        request: Request<permissionv1::GetPermissionGroupRequest>,
    ) -> Result<Response<permissionv1::PermissionGroup>, Status> {
        let req = request.into_inner();
        let Some(permissionv1::get_permission_group_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        let row = permission_group_repo::permission_groups_by_id(&self.state.db, id).await?;
        Ok(Response::new(group_proto(row)))
    }

    async fn create(
        &self,
        request: Request<permissionv1::CreatePermissionGroupRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        sys_permission_groups::ActiveModel {
            name: Set(data.name.clone().unwrap_or_default()),
            path: Set(data.path),
            module: Set(data.module),
            sort_order: Set(data.sort_order.map(|v| v as i64)),
            status: Set("ON".to_string()),
            description: Set(data.description),
            parent_id: Set(data.parent_id),
            tenant_id: Set(Some(0)),
            created_at: Set(Some(store::now())),
            updated_at: Set(Some(store::now())),
            ..Default::default()
        }
        .insert(&self.state.db)
        .await
        .map_err(db_status)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn update(
        &self,
        request: Request<permissionv1::UpdatePermissionGroupRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let row = sys_permission_groups::Entity::find_by_id(req.id)
            .one(&self.state.db)
            .await
            .map_err(db_status)?
            .ok_or_else(|| not_found("permission group"))?;
        let mut a: sys_permission_groups::ActiveModel = row.into();
        if let Some(data) = req.data {
            if let Some(v) = data.name {
                a.name = Set(v);
            }
            if let Some(v) = data.description {
                a.description = Set(Some(v));
            }
            if let Some(v) = data.sort_order {
                a.sort_order = Set(Some(v as i64));
            }
        }
        a.updated_at = Set(Some(store::now()));
        a.update(&self.state.db).await.map_err(db_status)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn delete(
        &self,
        request: Request<permissionv1::DeletePermissionGroupRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(permissionv1::delete_permission_group_request::QueryBy::Id(id)) = req.query_by
        else {
            return Err(bad("query_by required"));
        };
        permission_group_repo::delete_permission_groups(&self.state.db, id).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }
}
use crate::data::permission_group_repo;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use proto::proto::pagination::PagingRequest;
    use proto::proto::permission::service::v1::delete_permission_group_request::QueryBy;
    use proto::proto::permission::service::v1::get_permission_group_request::QueryBy as GetBy;
    use proto::proto::permission::service::v1::permission_group_service_server::PermissionGroupService as _;
    use proto::proto::permission::service::v1::{
        CreatePermissionGroupRequest, DeletePermissionGroupRequest, GetPermissionGroupRequest,
        PermissionGroup, UpdatePermissionGroupRequest,
    };
    use std::sync::Arc;

    fn group(id: i64) -> sys_permission_groups::Model {
        sys_permission_groups::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            description: None,
            status: "ON".into(),
            sort_order: Some(1),
            path: Some(format!("/g{id}")),
            tenant_id: Some(0),
            name: format!("g{id}"),
            module: Some("sys".into()),
            parent_id: None,
        }
    }

    fn group_data() -> Option<PermissionGroup> {
        Some(PermissionGroup {
            name: Some("内容管理".into()),
            path: Some("/content".into()),
            module: Some("content".into()),
            sort_order: Some(3),
            parent_id: Some(1),
            description: Some("d".into()),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn list_maps_the_paged_rows_and_their_total() {
        let state = Script::new().q([count_row(1)]).q([group(1)]).state();
        let svc = PermissionGroupService {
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
        assert_eq!(item.status, Some(1));
        assert_eq!(item.sort_order, Some(1));
        assert_eq!(item.module.as_deref(), Some("sys"));
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[0].contains("COUNT(*)"), "{}", log[0]);
        assert!(log[1].starts_with("SELECT"), "{}", log[1]);
        // The page query failing answers Internal.
        let svc = PermissionGroupService {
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
        let svc = PermissionGroupService {
            state: Script::new().q([count_row(4)]).state(),
        };
        let resp = svc
            .count(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.count, 4);
        let svc = PermissionGroupService {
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
        let req = |q: Option<GetBy>| {
            Request::new(GetPermissionGroupRequest {
                query_by: q,
                ..Default::default()
            })
        };
        let svc = PermissionGroupService {
            state: Script::new().q([group(2)]).state(),
        };
        let got = svc.get(req(Some(GetBy::Id(2)))).await.unwrap().into_inner();
        assert_eq!(got.id, Some(2));
        assert_eq!(got.name.as_deref(), Some("g2"));

        let svc = PermissionGroupService {
            state: state_bare(),
        };
        let err = svc.get(req(None)).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required")
        );
        let svc = PermissionGroupService {
            state: Script::new().none().state(),
        };
        let err = svc.get(req(Some(GetBy::Id(9)))).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn create_inserts_and_requires_the_data() {
        let svc = PermissionGroupService {
            state: state_bare(),
        };
        let err = svc
            .create(Request::new(CreatePermissionGroupRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        let state = Script::new().q([group(5)]).state();
        let svc = PermissionGroupService {
            state: Arc::clone(&state),
        };
        svc.create(Request::new(CreatePermissionGroupRequest {
            data: group_data(),
        }))
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 1);
        assert!(
            log[0].starts_with("INSERT INTO \"sys_permission_groups\""),
            "{}",
            log[0]
        );
        let svc = PermissionGroupService {
            state: state_bare(),
        };
        let err = svc
            .create(Request::new(CreatePermissionGroupRequest {
                data: group_data(),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn update_patches_the_present_fields() {
        let state = Script::new().q([group(1)]).q([group(1)]).state();
        let svc = PermissionGroupService {
            state: Arc::clone(&state),
        };
        svc.update(Request::new(UpdatePermissionGroupRequest {
            id: 1,
            data: Some(PermissionGroup {
                name: Some("改名".into()),
                description: Some("说明".into()),
                sort_order: Some(9),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(
            log[1].starts_with("UPDATE \"sys_permission_groups\""),
            "{}",
            log[1]
        );
        assert!(log[1].contains("\"sort_order\""), "{}", log[1]);

        // No data: still the timestamp-only write.
        let state = Script::new().q([group(1)]).q([group(1)]).state();
        let svc = PermissionGroupService {
            state: Arc::clone(&state),
        };
        svc.update(Request::new(UpdatePermissionGroupRequest {
            id: 1,
            data: None,
            ..Default::default()
        }))
        .await
        .unwrap();
        assert_eq!(sql_log(&state.db).len(), 2);

        // A missing row is not found.
        let svc = PermissionGroupService {
            state: Script::new().none().state(),
        };
        let err = svc
            .update(Request::new(UpdatePermissionGroupRequest {
                id: 1,
                data: None,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn delete_requires_the_id_discriminator() {
        let svc = PermissionGroupService {
            state: state_bare(),
        };
        let err = svc
            .delete(Request::new(DeletePermissionGroupRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "query_by required");

        let state = Script::new().exec(1).state();
        let svc = PermissionGroupService {
            state: Arc::clone(&state),
        };
        svc.delete(Request::new(DeletePermissionGroupRequest {
            query_by: Some(QueryBy::Id(1)),
        }))
        .await
        .unwrap();
        assert!(sql_log(&state.db)[0].starts_with("DELETE FROM \"sys_permission_groups\""));
        let svc = PermissionGroupService {
            state: state_bare(),
        };
        let err = svc
            .delete(Request::new(DeletePermissionGroupRequest {
                query_by: Some(QueryBy::Id(1)),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
