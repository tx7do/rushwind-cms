//! The dict-type service (dict_type_service.go).

use std::sync::Arc;

use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, Set};
use tonic::{Request, Response, Status};

use crate::state::{bad, db_status, not_found, AppState};
use store::entities::sys_dict_types;
use store::paging::fetch_paged;

// ── DictType ─────────────────────────────────────────────────────────

fn dict_type_proto(r: sys_dict_types::Model) -> proto::proto::dict::service::v1::DictType {
    proto::proto::dict::service::v1::DictType {
        id: Some(r.id),
        type_code: r.type_code,
        type_name: r.type_name,
        is_enabled: r.is_enabled,
        sort_order: r.sort_order.map(|v| v as u32),
        created_by: r.created_by,
        updated_by: r.updated_by,
        created_at: r.created_at.and_then(crate::state::ts_to_proto),
        updated_at: r.updated_at.and_then(crate::state::ts_to_proto),
        ..Default::default()
    }
}

pub struct DictTypeService {
    pub state: Arc<AppState>,
}

#[async_trait::async_trait]
impl proto::proto::dict::service::v1::dict_type_service_server::DictTypeService
    for DictTypeService
{
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<proto::proto::dict::service::v1::ListDictTypeResponse>, Status> {
        let (rows, total) = fetch_paged(
            &self.state.db,
            sys_dict_types::Entity::find(),
            &request.into_inner(),
        )
        .await
        .map_err(|e| Status::internal(e.message))?;
        Ok(Response::new(
            proto::proto::dict::service::v1::ListDictTypeResponse {
                items: rows.into_iter().map(dict_type_proto).collect(),
                total: total as i64,
            },
        ))
    }

    async fn count(
        &self,
        _request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<proto::proto::dict::service::v1::CountDictTypeResponse>, Status> {
        let total = sys_dict_types::Entity::find()
            .count(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(
            proto::proto::dict::service::v1::CountDictTypeResponse {
                count: total as i64,
            },
        ))
    }

    async fn get(
        &self,
        request: Request<proto::proto::dict::service::v1::GetDictTypeRequest>,
    ) -> Result<Response<proto::proto::dict::service::v1::DictType>, Status> {
        let req = request.into_inner();
        let row = match req.query_by {
            Some(proto::proto::dict::service::v1::get_dict_type_request::QueryBy::Id(id)) => {
                sys_dict_types::Entity::find_by_id(id)
                    .one(&self.state.db)
                    .await
            }
            Some(proto::proto::dict::service::v1::get_dict_type_request::QueryBy::Code(code)) => {
                sys_dict_types::Entity::find()
                    .filter(sys_dict_types::Column::TypeCode.eq(code))
                    .one(&self.state.db)
                    .await
            }
            None => return Err(bad("query_by required")),
        }
        .map_err(db_status)?
        .ok_or_else(|| not_found("dict type"))?;
        Ok(Response::new(dict_type_proto(row)))
    }

    async fn create(
        &self,
        request: Request<proto::proto::dict::service::v1::CreateDictTypeRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        sys_dict_types::ActiveModel {
            type_code: Set(Some(data.type_code.clone().unwrap_or_default())),
            type_name: Set(Some(data.type_name.clone().unwrap_or_default())),
            is_enabled: Set(data.is_enabled.or(Some(true))),
            sort_order: Set(data.sort_order.map(|v| v as i64)),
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
        request: Request<proto::proto::dict::service::v1::UpdateDictTypeRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let row = sys_dict_types::Entity::find_by_id(req.id)
            .one(&self.state.db)
            .await
            .map_err(db_status)?
            .ok_or_else(|| not_found("dict type"))?;
        let mut a: sys_dict_types::ActiveModel = row.into();
        if let Some(data) = req.data {
            if let Some(v) = data.type_code {
                a.type_code = Set(Some(v));
            }
            if let Some(v) = data.type_name {
                a.type_name = Set(Some(v));
            }
            if let Some(v) = data.is_enabled {
                a.is_enabled = Set(Some(v));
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
        request: Request<proto::proto::dict::service::v1::DeleteDictTypeRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        sys_dict_types::Entity::delete_many()
            .filter(sys_dict_types::Column::Id.is_in(req.ids))
            .exec(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use proto::proto::dict::service::v1::dict_type_service_server::DictTypeService as _;
    use proto::proto::dict::service::v1::get_dict_type_request::QueryBy as GetBy;
    use proto::proto::dict::service::v1::{
        CreateDictTypeRequest, DeleteDictTypeRequest, DictType, GetDictTypeRequest,
        UpdateDictTypeRequest,
    };
    use proto::proto::pagination::PagingRequest;
    use std::sync::Arc;

    fn dt_row(id: i64) -> sys_dict_types::Model {
        sys_dict_types::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            is_enabled: Some(true),
            sort_order: Some(1),
            tenant_id: Some(0),
            type_code: Some(format!("t{id}")),
            type_name: Some(format!("类型{id}")),
        }
    }

    fn dt_data() -> Option<DictType> {
        Some(DictType {
            type_code: Some("post_status".into()),
            type_name: Some("帖子状态".into()),
            is_enabled: Some(false),
            sort_order: Some(2),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn list_maps_the_paged_rows_and_their_total() {
        let state = Script::new().q([count_row(1)]).q([dt_row(1)]).state();
        let svc = DictTypeService {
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
        assert_eq!(item.type_code.as_deref(), Some("t1"));
        assert_eq!(item.sort_order, Some(1));
        assert!(item.is_enabled.unwrap());
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[0].contains("COUNT(*)"), "{}", log[0]);
        // The page query failing answers Internal.
        let svc = DictTypeService {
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
        let svc = DictTypeService {
            state: Script::new().q([count_row(3)]).state(),
        };
        let resp = svc
            .count(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.count, 3);
        let svc = DictTypeService {
            state: Script::new().q_err(db_err()).state(),
        };
        let err = svc
            .count(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn get_resolves_by_id_or_code_and_refuses_the_rest() {
        let req = |q: Option<GetBy>| {
            Request::new(GetDictTypeRequest {
                query_by: q,
                ..Default::default()
            })
        };
        let svc = DictTypeService {
            state: Script::new().q([dt_row(3)]).state(),
        };
        let got = svc.get(req(Some(GetBy::Id(3)))).await.unwrap().into_inner();
        assert_eq!(got.id, Some(3));
        // The by-code lookup rides the type-code column.
        let state = Script::new().q([dt_row(3)]).state();
        let svc = DictTypeService {
            state: Arc::clone(&state),
        };
        svc.get(req(Some(GetBy::Code("t3".into())))).await.unwrap();
        let log = sql_log(&state.db);
        assert!(log[0].contains(r#""type_code""#), "{}", log[0]);

        let svc = DictTypeService {
            state: state_bare(),
        };
        let err = svc.get(req(None)).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required")
        );
        let svc = DictTypeService {
            state: Script::new().none().state(),
        };
        let err = svc.get(req(Some(GetBy::Id(9)))).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn create_inserts_and_requires_the_data() {
        let svc = DictTypeService {
            state: state_bare(),
        };
        let err = svc
            .create(Request::new(CreateDictTypeRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        let state = Script::new().q([dt_row(4)]).state();
        let svc = DictTypeService {
            state: Arc::clone(&state),
        };
        svc.create(Request::new(CreateDictTypeRequest { data: dt_data() }))
            .await
            .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 1);
        assert!(
            log[0].starts_with("INSERT INTO \"sys_dict_types\""),
            "{}",
            log[0]
        );
        let svc = DictTypeService {
            state: state_bare(),
        };
        let err = svc
            .create(Request::new(CreateDictTypeRequest { data: dt_data() }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn update_patches_the_present_fields() {
        let state = Script::new().q([dt_row(1)]).q([dt_row(1)]).state();
        let svc = DictTypeService {
            state: Arc::clone(&state),
        };
        svc.update(Request::new(UpdateDictTypeRequest {
            id: 1,
            data: Some(DictType {
                type_code: Some("new_code".into()),
                type_name: Some("新名".into()),
                is_enabled: Some(false),
                sort_order: Some(7),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(
            log[1].starts_with("UPDATE \"sys_dict_types\""),
            "{}",
            log[1]
        );
        assert!(log[1].contains("\"type_code\""), "{}", log[1]);

        // A missing row is not found.
        let svc = DictTypeService {
            state: Script::new().none().state(),
        };
        let err = svc
            .update(Request::new(UpdateDictTypeRequest {
                id: 1,
                data: None,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn delete_sweeps_the_id_set() {
        let state = Script::new().exec(2).state();
        let svc = DictTypeService {
            state: Arc::clone(&state),
        };
        svc.delete(Request::new(DeleteDictTypeRequest { ids: vec![1, 2] }))
            .await
            .unwrap();
        assert!(sql_log(&state.db)[0].starts_with("DELETE FROM \"sys_dict_types\""));
        // The statement failing surfaces as Internal.
        let svc = DictTypeService {
            state: state_bare(),
        };
        let err = svc
            .delete(Request::new(DeleteDictTypeRequest { ids: vec![1] }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
