//! The permission service — the permission-point CRUD plus the
//! SyncPermissions trigger into the derived-permission rebuild
//! (permission_service.go; the rebuild itself lives in
//! permission_sync.rs).

use std::sync::Arc;

use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, Set};
use tonic::{Request, Response, Status};

use crate::data::{permission_repo, role_permission_repo};
use crate::service::constants::is_reserved_permission_code;
use crate::service::permission_sync;
use crate::state::{bad, db_status, not_found, ts_to_proto, AppState};
use proto::proto::permission::service::v1 as permissionv1;
use store::entities::{sys_permission_apis, sys_permission_menus, sys_permissions};
use store::paging::fetch_paged;

// ── Permission ───────────────────────────────────────────────────────

fn permission_proto(r: sys_permissions::Model) -> permissionv1::Permission {
    permissionv1::Permission {
        id: Some(r.id),
        name: Some(r.name),
        code: Some(r.code),
        description: r.description,
        status: Some(1),
        group_id: r.group_id,
        created_at: r.created_at.and_then(ts_to_proto),
        updated_at: r.updated_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

pub struct PermissionService {
    pub state: Arc<AppState>,
}

#[async_trait::async_trait]
impl permissionv1::permission_service_server::PermissionService for PermissionService {
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<permissionv1::ListPermissionResponse>, Status> {
        let (rows, total) = fetch_paged(
            &self.state.db,
            sys_permissions::Entity::find(),
            &request.into_inner(),
        )
        .await
        .map_err(|e| Status::internal(e.message))?;
        Ok(Response::new(permissionv1::ListPermissionResponse {
            items: rows.into_iter().map(permission_proto).collect(),
            total: total as i64,
        }))
    }

    async fn count(
        &self,
        _request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<permissionv1::CountPermissionResponse>, Status> {
        let total = sys_permissions::Entity::find()
            .count(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(permissionv1::CountPermissionResponse {
            count: total as i64,
        }))
    }

    async fn get(
        &self,
        request: Request<permissionv1::GetPermissionRequest>,
    ) -> Result<Response<permissionv1::Permission>, Status> {
        let req = request.into_inner();
        let Some(permissionv1::get_permission_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        let row = permission_repo::permissions_by_id(&self.state.db, id).await?;
        Ok(Response::new(permission_proto(row)))
    }

    async fn create(
        &self,
        request: Request<permissionv1::CreatePermissionRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        // 权限码保留字校验：sys: 命名空间在服务端承载判定语义，用户自建
        // 权限不得占用（堵伪造登录资格等权限语义）。
        if is_reserved_permission_code(&data.code.clone().unwrap_or_default()) {
            return Err(bad("permission code is reserved"));
        }
        sys_permissions::ActiveModel {
            name: Set(data.name.clone().unwrap_or_default()),
            code: Set(data.code.clone().unwrap_or_default()),
            description: Set(data.description),
            group_id: Set(data.group_id),
            status: Set("ON".to_string()),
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
        request: Request<permissionv1::UpdatePermissionRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        // 权限码保留字校验：与 Create 同口径——更新不得把 code 改成
        // sys: 命名空间的保留码。
        if let Some(code) = req.data.as_ref().and_then(|d| d.code.as_deref()) {
            if is_reserved_permission_code(code) {
                return Err(bad("permission code is reserved"));
            }
        }
        let row = sys_permissions::Entity::find_by_id(req.id)
            .one(&self.state.db)
            .await
            .map_err(db_status)?
            .ok_or_else(|| not_found("permission"))?;
        let mut a: sys_permissions::ActiveModel = row.into();
        if let Some(data) = req.data {
            if let Some(v) = data.name {
                a.name = Set(v);
            }
            if let Some(v) = data.description {
                a.description = Set(Some(v));
            }
        }
        a.updated_at = Set(Some(store::now()));
        a.update(&self.state.db).await.map_err(db_status)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn delete(
        &self,
        request: Request<permissionv1::DeletePermissionRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        match req.query_by {
            Some(permissionv1::delete_permission_request::QueryBy::Id(id)) => {
                permission_repo::delete_permissions(&self.state.db, id).await?;
            }
            Some(permissionv1::delete_permission_request::QueryBy::GroupId(gid)) => {
                sys_permissions::Entity::delete_many()
                    .filter(sys_permissions::Column::GroupId.eq(gid))
                    .exec(&self.state.db)
                    .await
                    .map_err(db_status)?;
            }
            Some(permissionv1::delete_permission_request::QueryBy::Code(code)) => {
                sys_permissions::Entity::delete_many()
                    .filter(sys_permissions::Column::Code.eq(code))
                    .exec(&self.state.db)
                    .await
                    .map_err(db_status)?;
            }
            None => return Err(bad("query_by required")),
        }
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn sync_permissions(
        &self,
        request: Request<permissionv1::SyncPermissionsRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        // The enabled menu set is the input — the caller's menu
        // scan runs here (the reference splits it across its BFF);
        // only the operator identity rides the request.
        permission_sync::sync_permissions(&self.state.db, req.operator_id).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    /// ListPermissionResources — 按权限 id（或角色 id 归并出的权限 id）
    /// 查关联资源 id，按资源类型分组返回（参照 permission_service.go 的
    /// RoleIds 分支 + permission_repo.go 的分组查询）。
    async fn list_permission_resources(
        &self,
        request: Request<permissionv1::ListPermissionResourcesRequest>,
    ) -> Result<Response<permissionv1::ListPermissionResourcesResponse>, Status> {
        let mut req = request.into_inner();
        if req.permission_ids.is_empty() && req.role_ids.is_empty() {
            return Err(bad("permission_ids and role_ids cannot be both empty"));
        }

        // RoleIds 分支：角色 → 权限 id，并入后按 Unique 去重（保持首现序）。
        if !req.role_ids.is_empty() {
            let limit =
                role_permission_repo::permission_ids_by_role_ids(&self.state.db, &req.role_ids)
                    .await?;
            req.permission_ids.extend(limit);
            let mut seen = std::collections::HashSet::new();
            req.permission_ids.retain(|v| seen.insert(*v));
        }

        // repo 层守卫：归并后仍无权限 id 即拒（参照的 "invalid parameter"）。
        if req.permission_ids.is_empty() {
            return Err(bad("invalid parameter"));
        }
        let ids = req.permission_ids.clone();

        // 逐请求的类型查询：命中类型即使空集也入 map（参照语义），
        // 未知类型跳过。
        let mut resources = std::collections::HashMap::new();
        for ty in &req.resource_types {
            match permissionv1::list_permission_resources_request::ResourceType::try_from(*ty) {
                Ok(permissionv1::list_permission_resources_request::ResourceType::Api) => {
                    let rows = sys_permission_apis::Entity::find()
                        .filter(sys_permission_apis::Column::PermissionId.is_in(ids.clone()))
                        .all(&self.state.db)
                        .await
                        .map_err(db_status)?;
                    resources.insert(
                        *ty,
                        permissionv1::PermissionResourceIds {
                            ids: rows.into_iter().map(|r| r.api_id).collect(),
                        },
                    );
                }
                Ok(permissionv1::list_permission_resources_request::ResourceType::Menu) => {
                    let rows = sys_permission_menus::Entity::find()
                        .filter(sys_permission_menus::Column::PermissionId.is_in(ids.clone()))
                        .all(&self.state.db)
                        .await
                        .map_err(db_status)?;
                    resources.insert(
                        *ty,
                        permissionv1::PermissionResourceIds {
                            ids: rows.into_iter().map(|r| r.menu_id).collect(),
                        },
                    );
                }
                _ => continue,
            }
        }
        Ok(Response::new(
            permissionv1::ListPermissionResourcesResponse { resources },
        ))
    }

    /// ListPermissionCodesByIds — 按权限 id 查 code 列表（空集直接返回
    /// 空：参照的 ent `IDIn()` 空集即空结果）。
    async fn list_permission_codes_by_ids(
        &self,
        request: Request<permissionv1::ListPermissionCodesByIdsRequest>,
    ) -> Result<Response<permissionv1::ListPermissionCodesByIdsResponse>, Status> {
        let req = request.into_inner();
        if req.permission_ids.is_empty() {
            return Ok(Response::new(
                permissionv1::ListPermissionCodesByIdsResponse::default(),
            ));
        }
        let ids: Vec<i64> = req.permission_ids.clone();
        let rows = sys_permissions::Entity::find()
            .filter(sys_permissions::Column::Id.is_in(ids))
            .all(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(
            permissionv1::ListPermissionCodesByIdsResponse {
                permission_codes: rows.into_iter().map(|r| r.code).collect(),
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use proto::proto::pagination::PagingRequest;
    use proto::proto::permission::service::v1::delete_permission_request::QueryBy as DeleteBy;
    use proto::proto::permission::service::v1::get_permission_request::QueryBy as GetBy;
    use proto::proto::permission::service::v1::list_permission_resources_request::ResourceType;
    use proto::proto::permission::service::v1::permission_service_server::PermissionService as _;
    use proto::proto::permission::service::v1::{
        CreatePermissionRequest, DeletePermissionRequest, GetPermissionRequest,
        ListPermissionCodesByIdsRequest, ListPermissionResourcesRequest, Permission,
        SyncPermissionsRequest, UpdatePermissionRequest,
    };
    use std::sync::Arc;

    fn perm(id: i64) -> sys_permissions::Model {
        sys_permissions::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            status: "ON".into(),
            description: None,
            tenant_id: Some(0),
            name: format!("perm-{id}"),
            code: format!("task:act-{id}"),
            group_id: Some(2),
        }
    }

    fn api_binding(id: i64, permission_id: i64, api_id: i64) -> sys_permission_apis::Model {
        sys_permission_apis::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            tenant_id: Some(0),
            permission_id,
            api_id,
        }
    }

    fn menu_binding(id: i64, permission_id: i64, menu_id: i64) -> sys_permission_menus::Model {
        sys_permission_menus::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            tenant_id: Some(0),
            permission_id,
            menu_id,
        }
    }

    fn role_binding(
        id: i64,
        role_id: i64,
        permission_id: i64,
    ) -> store::entities::sys_role_permissions::Model {
        store::entities::sys_role_permissions::Model {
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

    fn perm_data(code: &str) -> Option<Permission> {
        Some(Permission {
            name: Some("查看任务".into()),
            code: Some(code.into()),
            group_id: Some(2),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn list_maps_the_paged_rows_and_their_total() {
        let state = Script::new().q([count_row(1)]).q([perm(1)]).state();
        let svc = PermissionService {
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
        assert_eq!(item.group_id, Some(2));
        assert!(item.code.as_deref().unwrap().starts_with("task:"));
        // The count precedes the page select.
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[0].contains("COUNT(*)"), "{}", log[0]);
        assert!(log[1].starts_with("SELECT"), "{}", log[1]);
        // The page query failing answers Internal.
        let svc = PermissionService {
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
        let svc = PermissionService {
            state: Script::new().q([count_row(7)]).state(),
        };
        let resp = svc
            .count(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.count, 7);
        let svc = PermissionService {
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
            Request::new(GetPermissionRequest {
                query_by: q,
                ..Default::default()
            })
        };
        let svc = PermissionService {
            state: Script::new().q([perm(3)]).state(),
        };
        let got = svc.get(req(Some(GetBy::Id(3)))).await.unwrap().into_inner();
        assert_eq!(got.id, Some(3));
        assert_eq!(got.name.as_deref(), Some("perm-3"));

        let svc = PermissionService {
            state: state_bare(),
        };
        let err = svc.get(req(None)).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required")
        );
        // A miss is the repo's not-found answer.
        let svc = PermissionService {
            state: Script::new().none().state(),
        };
        let err = svc.get(req(Some(GetBy::Id(9)))).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn create_refuses_reserved_codes_and_inserts_the_rest() {
        let svc = PermissionService {
            state: state_bare(),
        };
        let err = svc
            .create(Request::new(CreatePermissionRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");
        // The sys: namespace is server-owned.
        let svc = PermissionService {
            state: state_bare(),
        };
        let err = svc
            .create(Request::new(CreatePermissionRequest {
                data: perm_data("sys:access_backend"),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "permission code is reserved");

        let state = Script::new().q([perm(4)]).state();
        let svc = PermissionService {
            state: Arc::clone(&state),
        };
        svc.create(Request::new(CreatePermissionRequest {
            data: perm_data("task:view"),
        }))
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 1);
        assert!(
            log[0].starts_with("INSERT INTO \"sys_permissions\""),
            "{}",
            log[0]
        );
        // A failing insert surfaces as Internal.
        let svc = PermissionService {
            state: state_bare(),
        };
        let err = svc
            .create(Request::new(CreatePermissionRequest {
                data: perm_data("task:view"),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn update_patches_and_refuses_reserved_codes() {
        // The reserved-code gate leads, before any query.
        let svc = PermissionService {
            state: state_bare(),
        };
        let err = svc
            .update(Request::new(UpdatePermissionRequest {
                id: 3,
                data: perm_data("sys:kick"),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "permission code is reserved");

        // A missing row is not found.
        let svc = PermissionService {
            state: Script::new().none().state(),
        };
        let err = svc
            .update(Request::new(UpdatePermissionRequest {
                id: 3,
                data: None,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);

        // The happy path: find, then the patch write.
        let state = Script::new().q([perm(3)]).q([perm(3)]).state();
        let svc = PermissionService {
            state: Arc::clone(&state),
        };
        svc.update(Request::new(UpdatePermissionRequest {
            id: 3,
            data: Some(Permission {
                name: Some("改名".into()),
                description: Some("说明".into()),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(
            log[0].contains(r#"WHERE "sys_permissions"."id" = $1"#),
            "{}",
            log[0]
        );
        assert!(
            log[1].starts_with("UPDATE \"sys_permissions\""),
            "{}",
            log[1]
        );
        assert!(log[1].contains("\"name\""), "{}", log[1]);
    }

    #[tokio::test]
    async fn delete_supports_all_three_discriminators() {
        let svc = PermissionService {
            state: state_bare(),
        };
        let err = svc
            .delete(Request::new(DeletePermissionRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "query_by required");

        // By id: the repo's delete_by_id.
        let state = Script::new().exec(1).state();
        let svc = PermissionService {
            state: Arc::clone(&state),
        };
        svc.delete(Request::new(DeletePermissionRequest {
            query_by: Some(DeleteBy::Id(3)),
        }))
        .await
        .unwrap();
        assert!(sql_log(&state.db)[0].starts_with("DELETE FROM \"sys_permissions\""));

        // By group id and by code: the bulk deletes.
        let state = Script::new().exec(2).state();
        let svc = PermissionService {
            state: Arc::clone(&state),
        };
        svc.delete(Request::new(DeletePermissionRequest {
            query_by: Some(DeleteBy::GroupId(2)),
        }))
        .await
        .unwrap();
        assert!(sql_log(&state.db)[0].starts_with("DELETE FROM \"sys_permissions\""));
        let state = Script::new().exec(3).state();
        let svc = PermissionService {
            state: Arc::clone(&state),
        };
        svc.delete(Request::new(DeletePermissionRequest {
            query_by: Some(DeleteBy::Code("task:x".into())),
        }))
        .await
        .unwrap();
        assert!(sql_log(&state.db)[0].starts_with("DELETE FROM \"sys_permissions\""));

        // Nothing queued: Internal.
        let svc = PermissionService {
            state: state_bare(),
        };
        let err = svc
            .delete(Request::new(DeletePermissionRequest {
                query_by: Some(DeleteBy::Id(3)),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn sync_permissions_surfaces_the_db_failure() {
        // The enabled-menu scan leads; an empty queue fails it.
        let svc = PermissionService {
            state: state_bare(),
        };
        let err = svc
            .sync_permissions(Request::new(SyncPermissionsRequest {
                operator_id: Some(7),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn list_permission_resources_merges_roles_and_groups_the_types() {
        let req = |role_ids: Vec<i64>, permission_ids: Vec<i64>, types: Vec<i32>| {
            Request::new(ListPermissionResourcesRequest {
                role_ids,
                permission_ids,
                resource_types: types,
            })
        };
        // Both id sets empty: refused before any query.
        let svc = PermissionService {
            state: state_bare(),
        };
        let err = svc
            .list_permission_resources(req(vec![], vec![], vec![]))
            .await
            .unwrap_err();
        assert_eq!(
            err.message(),
            "permission_ids and role_ids cannot be both empty"
        );

        // Role ids merge into the permission set; the api type queries its table.
        let state = Script::new()
            .q([role_binding(1, 4, 10), role_binding(2, 4, 11)])
            .q([api_binding(1, 10, 100)])
            .state();
        let svc = PermissionService {
            state: Arc::clone(&state),
        };
        let resp = svc
            .list_permission_resources(req(vec![4], vec![10], vec![ResourceType::Api as i32]))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            resp.resources
                .get(&(ResourceType::Api as i32))
                .map(|r| r.ids.clone()),
            Some(vec![100])
        );

        // Roles producing no permissions: the repo guard refuses.
        let svc = PermissionService {
            state: Script::new().none().state(),
        };
        let err = svc
            .list_permission_resources(req(vec![4], vec![], vec![ResourceType::Api as i32]))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "invalid parameter");

        // The menu type rides its own table; an unknown type is skipped
        // without a query.
        let state = Script::new().q([menu_binding(1, 10, 7)]).state();
        let svc = PermissionService {
            state: Arc::clone(&state),
        };
        let resp = svc
            .list_permission_resources(req(vec![], vec![10], vec![ResourceType::Menu as i32]))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(
            resp.resources
                .get(&(ResourceType::Menu as i32))
                .map(|r| r.ids.clone()),
            Some(vec![7])
        );
        let svc = PermissionService {
            state: Script::new().state(),
        };
        let resp = svc
            .list_permission_resources(req(vec![], vec![10], vec![0]))
            .await
            .unwrap()
            .into_inner();
        assert!(resp.resources.is_empty());

        // The resource query failing answers Internal.
        let svc = PermissionService {
            state: state_bare(),
        };
        let err = svc
            .list_permission_resources(req(vec![], vec![10], vec![ResourceType::Api as i32]))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn list_permission_codes_by_ids_short_circuits_the_empty_set() {
        // Empty ids answer the default response without a statement.
        let state = Script::new().state();
        let svc = PermissionService {
            state: Arc::clone(&state),
        };
        let resp = svc
            .list_permission_codes_by_ids(Request::new(ListPermissionCodesByIdsRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert!(resp.permission_codes.is_empty());
        assert!(sql_log(&state.db).is_empty());

        // Non-empty ids read the codes.
        let state = Script::new().q([perm(1), perm(2)]).state();
        let svc = PermissionService {
            state: Arc::clone(&state),
        };
        let resp = svc
            .list_permission_codes_by_ids(Request::new(ListPermissionCodesByIdsRequest {
                permission_ids: vec![1, 2],
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.permission_codes.len(), 2);
        // The select failing answers Internal.
        let svc = PermissionService {
            state: Script::new().q_err(db_err()).state(),
        };
        let err = svc
            .list_permission_codes_by_ids(Request::new(ListPermissionCodesByIdsRequest {
                permission_ids: vec![1],
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
