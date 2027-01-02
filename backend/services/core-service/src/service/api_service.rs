//! The api service — the sys-apis registry CRUD plus the route-table
//! sync upsert by operation id (api_service.go).

use std::sync::Arc;

use sea_orm::{ActiveModelTrait, EntityTrait, PaginatorTrait, Set};
use tonic::{Request, Response, Status};

use crate::state::{bad, db_status, not_found, ts_to_proto, AppState};
use store::entities::sys_apis;
use store::paging::fetch_paged;

use proto::proto::permission::service::v1 as permissionv1;

fn api_proto(r: sys_apis::Model) -> permissionv1::Api {
    permissionv1::Api {
        id: Some(r.id),
        operation: r.operation,
        path: r.path,
        method: r.method,
        module: r.module,
        module_description: r.module_description,
        description: r.description,
        scope: None,
        status: Some(1),
        created_at: r.created_at.and_then(ts_to_proto),
        updated_at: r.updated_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

pub struct ApiService {
    pub state: Arc<AppState>,
}

#[async_trait::async_trait]
impl permissionv1::api_service_server::ApiService for ApiService {
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<permissionv1::ListApiResponse>, Status> {
        let (rows, total) = fetch_paged(
            &self.state.db,
            sys_apis::Entity::find(),
            &request.into_inner(),
        )
        .await
        .map_err(|e| Status::internal(e.message))?;
        Ok(Response::new(permissionv1::ListApiResponse {
            items: rows.into_iter().map(api_proto).collect(),
            total: total as i64,
        }))
    }

    async fn count(
        &self,
        _request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<permissionv1::CountApiResponse>, Status> {
        let total = sys_apis::Entity::find()
            .count(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(permissionv1::CountApiResponse {
            count: total as i64,
        }))
    }

    async fn get(
        &self,
        request: Request<permissionv1::GetApiRequest>,
    ) -> Result<Response<permissionv1::Api>, Status> {
        let req = request.into_inner();
        let Some(permissionv1::get_api_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        let row = api_repo::apis_by_id(&self.state.db, id).await?;
        Ok(Response::new(api_proto(row)))
    }

    async fn create(
        &self,
        request: Request<permissionv1::CreateApiRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        sys_apis::ActiveModel {
            operation: Set(Some(data.operation.clone().unwrap_or_default())),
            path: Set(Some(data.path.clone().unwrap_or_default())),
            method: Set(Some(data.method.clone().unwrap_or_default())),
            module: Set(data.module),
            module_description: Set(data.module_description),
            description: Set(data.description),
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
        request: Request<permissionv1::UpdateApiRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let row = sys_apis::Entity::find_by_id(req.id)
            .one(&self.state.db)
            .await
            .map_err(db_status)?
            .ok_or_else(|| not_found("api"))?;
        let mut a: sys_apis::ActiveModel = row.into();
        if let Some(data) = req.data {
            if let Some(v) = data.description {
                a.description = Set(Some(v));
            }
            if let Some(v) = data.module_description {
                a.module_description = Set(Some(v));
            }
        }
        a.updated_at = Set(Some(store::now()));
        a.update(&self.state.db).await.map_err(db_status)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn delete(
        &self,
        request: Request<permissionv1::DeleteApiRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(permissionv1::delete_api_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        api_repo::delete_apis(&self.state.db, id).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }
    async fn sync_apis(
        &self,
        request: Request<permissionv1::SyncApisRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        // Upsert by operation: insert missing, refresh path/method of
        // existing (the BFF ships the route table it generated).
        let now = store::now();
        for api in req.apis {
            match api_repo::apis_by_operation(
                &self.state.db,
                &api.operation.clone().unwrap_or_default(),
            )
            .await?
            {
                Some(row) => {
                    let mut a: sys_apis::ActiveModel = row.into();
                    a.path = Set(api.path.clone());
                    a.method = Set(api.method.clone());
                    a.updated_at = Set(Some(now));
                    api_repo::update_apis(&self.state.db, a).await?;
                }
                None => {
                    api_repo::insert_apis(
                        &self.state.db,
                        sys_apis::ActiveModel {
                            operation: Set(Some(api.operation.clone().unwrap_or_default())),
                            path: Set(Some(api.path.clone().unwrap_or_default())),
                            method: Set(Some(api.method.clone().unwrap_or_default())),
                            module: Set(api.module.clone()),
                            description: Set(api.description.clone()),
                            status: Set("ON".to_string()),
                            tenant_id: Set(Some(0)),
                            created_at: Set(Some(now)),
                            updated_at: Set(Some(now)),
                            ..Default::default()
                        },
                    )
                    .await?;
                }
            }
        }
        Ok(Response::new(pbjson_types::Empty {}))
    }
}
use crate::data::api_repo;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use proto::proto::pagination::PagingRequest;
    use proto::proto::permission::service::v1::api_service_server::ApiService as _;
    use proto::proto::permission::service::v1::delete_api_request::QueryBy as DeleteBy;
    use proto::proto::permission::service::v1::get_api_request::QueryBy as GetBy;
    use proto::proto::permission::service::v1::{
        Api, CreateApiRequest, DeleteApiRequest, GetApiRequest, SyncApisRequest, UpdateApiRequest,
    };
    use std::sync::Arc;

    fn api_row(id: i64) -> sys_apis::Model {
        sys_apis::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            status: "ON".into(),
            tenant_id: Some(0),
            description: Some("说明".into()),
            module: Some("task".into()),
            module_description: None,
            operation: Some(format!("core.task.api{id}")),
            path: Some(format!("/p{id}")),
            method: Some("GET".into()),
            scope: None,
        }
    }

    fn api_data() -> Option<Api> {
        Some(Api {
            operation: Some("core.task.create".into()),
            path: Some("/tasks".into()),
            method: Some("POST".into()),
            module: Some("task".into()),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn list_maps_the_paged_rows_and_their_total() {
        let state = Script::new().q([count_row(1)]).q([api_row(1)]).state();
        let svc = ApiService {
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
        assert_eq!(item.method.as_deref(), Some("GET"));
        assert_eq!(item.operation.as_deref(), Some("core.task.api1"));
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[0].contains("COUNT(*)"), "{}", log[0]);
        assert!(log[1].starts_with("SELECT"), "{}", log[1]);
        // The page query failing answers Internal.
        let svc = ApiService {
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
        let svc = ApiService {
            state: Script::new().q([count_row(6)]).state(),
        };
        let resp = svc
            .count(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.count, 6);
        let svc = ApiService {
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
            Request::new(GetApiRequest {
                query_by: q,
                ..Default::default()
            })
        };
        let svc = ApiService {
            state: Script::new().q([api_row(3)]).state(),
        };
        let got = svc.get(req(Some(GetBy::Id(3)))).await.unwrap().into_inner();
        assert_eq!(got.id, Some(3));
        assert_eq!(got.path.as_deref(), Some("/p3"));

        let svc = ApiService {
            state: state_bare(),
        };
        let err = svc.get(req(None)).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required")
        );
        let svc = ApiService {
            state: Script::new().none().state(),
        };
        let err = svc.get(req(Some(GetBy::Id(9)))).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn create_inserts_and_requires_the_data() {
        let svc = ApiService {
            state: state_bare(),
        };
        let err = svc
            .create(Request::new(CreateApiRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        let state = Script::new().q([api_row(4)]).state();
        let svc = ApiService {
            state: Arc::clone(&state),
        };
        svc.create(Request::new(CreateApiRequest { data: api_data() }))
            .await
            .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 1);
        assert!(log[0].starts_with("INSERT INTO \"sys_apis\""), "{}", log[0]);
        let svc = ApiService {
            state: state_bare(),
        };
        let err = svc
            .create(Request::new(CreateApiRequest { data: api_data() }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn update_patches_the_descriptions() {
        let state = Script::new().q([api_row(1)]).q([api_row(1)]).state();
        let svc = ApiService {
            state: Arc::clone(&state),
        };
        svc.update(Request::new(UpdateApiRequest {
            id: 1,
            data: Some(Api {
                description: Some("新说明".into()),
                module_description: Some("模块说明".into()),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[1].starts_with("UPDATE \"sys_apis\""), "{}", log[1]);
        assert!(log[1].contains("\"description\""), "{}", log[1]);

        // A missing row is not found.
        let svc = ApiService {
            state: Script::new().none().state(),
        };
        let err = svc
            .update(Request::new(UpdateApiRequest {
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
        let svc = ApiService {
            state: state_bare(),
        };
        let err = svc
            .delete(Request::new(DeleteApiRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "query_by required");

        let state = Script::new().exec(1).state();
        let svc = ApiService {
            state: Arc::clone(&state),
        };
        svc.delete(Request::new(DeleteApiRequest {
            query_by: Some(DeleteBy::Id(1)),
        }))
        .await
        .unwrap();
        assert!(sql_log(&state.db)[0].starts_with("DELETE FROM \"sys_apis\""));
        let svc = ApiService {
            state: state_bare(),
        };
        let err = svc
            .delete(Request::new(DeleteApiRequest {
                query_by: Some(DeleteBy::Id(1)),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn sync_apis_upserts_each_operation() {
        // An empty route table writes nothing.
        let state = Script::new().state();
        let svc = ApiService {
            state: Arc::clone(&state),
        };
        svc.sync_apis(Request::new(SyncApisRequest::default()))
            .await
            .unwrap();
        assert!(sql_log(&state.db).is_empty());

        // A registered operation updates in place (lookup, then the write).
        let state = Script::new().q([api_row(1)]).q([api_row(1)]).state();
        let svc = ApiService {
            state: Arc::clone(&state),
        };
        svc.sync_apis(Request::new(SyncApisRequest {
            apis: vec![api_data().unwrap()],
        }))
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[0].contains("\"operation\""), "{}", log[0]);
        assert!(log[1].starts_with("UPDATE \"sys_apis\""), "{}", log[1]);

        // A new operation inserts.
        let state = Script::new().none().q([api_row(2)]).state();
        let svc = ApiService {
            state: Arc::clone(&state),
        };
        svc.sync_apis(Request::new(SyncApisRequest {
            apis: vec![api_data().unwrap()],
        }))
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[1].starts_with("INSERT INTO \"sys_apis\""), "{}", log[1]);

        // The lookup failing answers Internal.
        let svc = ApiService {
            state: state_bare(),
        };
        let err = svc
            .sync_apis(Request::new(SyncApisRequest {
                apis: vec![api_data().unwrap()],
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
