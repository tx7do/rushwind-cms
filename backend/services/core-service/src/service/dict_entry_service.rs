//! The dict-entry service (dict_entry_service.go).

use std::sync::Arc;

use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, Set};
use tonic::{Request, Response, Status};

use crate::state::{bad, db_status, not_found, AppState};
use store::entities::{sys_dict_entries, sys_dict_types};
use store::paging::fetch_paged;

// ── DictEntry ────────────────────────────────────────────────────────

fn dict_entry_proto(r: sys_dict_entries::Model) -> proto::proto::dict::service::v1::DictEntry {
    proto::proto::dict::service::v1::DictEntry {
        id: Some(r.id),
        type_id: r.type_id,
        entry_value: Some(r.entry_value),
        numeric_value: r.numeric_value,
        is_enabled: r.is_enabled,
        sort_order: r.sort_order.map(|v| v as u32),
        created_by: r.created_by,
        updated_by: r.updated_by,
        created_at: r.created_at.and_then(crate::state::ts_to_proto),
        updated_at: r.updated_at.and_then(crate::state::ts_to_proto),
        ..Default::default()
    }
}

pub struct DictEntryService {
    pub state: Arc<AppState>,
}

#[async_trait::async_trait]
impl proto::proto::dict::service::v1::dict_entry_service_server::DictEntryService
    for DictEntryService
{
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<proto::proto::dict::service::v1::ListDictEntryResponse>, Status> {
        let (rows, total) = fetch_paged(
            &self.state.db,
            sys_dict_entries::Entity::find(),
            &request.into_inner(),
        )
        .await
        .map_err(|e| Status::internal(e.message))?;
        Ok(Response::new(
            proto::proto::dict::service::v1::ListDictEntryResponse {
                items: rows.into_iter().map(dict_entry_proto).collect(),
                total: total as i64,
            },
        ))
    }

    async fn count(
        &self,
        _request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<proto::proto::dict::service::v1::CountDictEntryResponse>, Status> {
        let total = sys_dict_entries::Entity::find()
            .count(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(
            proto::proto::dict::service::v1::CountDictEntryResponse {
                count: total as i64,
            },
        ))
    }

    async fn list_by_type_code(
        &self,
        request: Request<proto::proto::dict::service::v1::ListDictEntryByTypeCodeRequest>,
    ) -> Result<Response<proto::proto::dict::service::v1::ListDictEntryByTypeCodeResponse>, Status>
    {
        let req = request.into_inner();
        let type_id = sys_dict_types::Entity::find()
            .filter(sys_dict_types::Column::TypeCode.eq(req.type_code))
            .one(&self.state.db)
            .await
            .map_err(db_status)?
            .ok_or_else(|| not_found("dict type"))?
            .id;
        let rows = sys_dict_entries::Entity::find()
            .filter(sys_dict_entries::Column::TypeId.eq(type_id))
            .all(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(
            proto::proto::dict::service::v1::ListDictEntryByTypeCodeResponse {
                items: rows.into_iter().map(dict_entry_proto).collect(),
            },
        ))
    }

    async fn create(
        &self,
        request: Request<proto::proto::dict::service::v1::CreateDictEntryRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        sys_dict_entries::ActiveModel {
            type_id: Set(data.type_id),
            entry_value: Set(data.entry_value.unwrap_or_default()),
            numeric_value: Set(data.numeric_value),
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
        request: Request<proto::proto::dict::service::v1::UpdateDictEntryRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let row = sys_dict_entries::Entity::find_by_id(req.id)
            .one(&self.state.db)
            .await
            .map_err(db_status)?
            .ok_or_else(|| not_found("dict entry"))?;
        let mut a: sys_dict_entries::ActiveModel = row.into();
        if let Some(data) = req.data {
            if let Some(v) = data.type_id {
                a.type_id = Set(Some(v));
            }
            if let Some(v) = data.entry_value {
                a.entry_value = Set(v);
            }
            if let Some(v) = data.numeric_value {
                a.numeric_value = Set(Some(v));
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
        request: Request<proto::proto::dict::service::v1::DeleteDictEntryRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        sys_dict_entries::Entity::delete_many()
            .filter(sys_dict_entries::Column::Id.is_in(req.ids))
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
    use proto::proto::dict::service::v1::dict_entry_service_server::DictEntryService as _;
    use proto::proto::dict::service::v1::{
        CreateDictEntryRequest, DeleteDictEntryRequest, DictEntry, ListDictEntryByTypeCodeRequest,
        UpdateDictEntryRequest,
    };
    use proto::proto::pagination::PagingRequest;
    use std::sync::Arc;

    fn de_row(id: i64, type_id: i64) -> sys_dict_entries::Model {
        sys_dict_entries::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            sort_order: Some(1),
            is_enabled: Some(true),
            tenant_id: Some(0),
            entry_value: format!("v{id}"),
            numeric_value: Some(1),
            type_id: Some(type_id),
        }
    }

    fn de_data() -> Option<DictEntry> {
        Some(DictEntry {
            type_id: Some(5),
            entry_value: Some("enabled".into()),
            numeric_value: Some(2),
            is_enabled: Some(false),
            sort_order: Some(3),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn list_maps_the_paged_rows_and_their_total() {
        let state = Script::new().q([count_row(1)]).q([de_row(1, 5)]).state();
        let svc = DictEntryService {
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
        assert_eq!(item.entry_value.as_deref(), Some("v1"));
        assert_eq!(item.type_id, Some(5));
        assert_eq!(item.numeric_value, Some(1));
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[0].contains("COUNT(*)"), "{}", log[0]);
        // The page query failing answers Internal.
        let svc = DictEntryService {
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
        let svc = DictEntryService {
            state: Script::new().q([count_row(8)]).state(),
        };
        let resp = svc
            .count(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.count, 8);
        let svc = DictEntryService {
            state: Script::new().q_err(db_err()).state(),
        };
        let err = svc
            .count(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn list_by_type_code_resolves_the_type_then_its_entries() {
        // The type miss is not found.
        let svc = DictEntryService {
            state: Script::new().none().state(),
        };
        let err = svc
            .list_by_type_code(Request::new(ListDictEntryByTypeCodeRequest {
                type_code: "missing".into(),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);

        // The hit rides the type_id column.
        let state = Script::new()
            .q([sys_dict_types::Model { ..dt_fixture(5) }])
            .q([de_row(1, 5), de_row(2, 5)])
            .state();
        let svc = DictEntryService {
            state: Arc::clone(&state),
        };
        let resp = svc
            .list_by_type_code(Request::new(ListDictEntryByTypeCodeRequest {
                type_code: "t5".into(),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.items.len(), 2);
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[0].contains("\"type_code\""), "{}", log[0]);
        assert!(log[1].contains("\"type_id\""), "{}", log[1]);
        // The entries query failing answers Internal.
        let svc = DictEntryService {
            state: Script::new()
                .q([sys_dict_types::Model { ..dt_fixture(5) }])
                .q_err(db_err())
                .state(),
        };
        let err = svc
            .list_by_type_code(Request::new(ListDictEntryByTypeCodeRequest {
                type_code: "t5".into(),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    fn dt_fixture(id: i64) -> sys_dict_types::Model {
        sys_dict_types::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            is_enabled: Some(true),
            sort_order: None,
            tenant_id: Some(0),
            type_code: Some(format!("t{id}")),
            type_name: None,
        }
    }

    #[tokio::test]
    async fn create_inserts_and_requires_the_data() {
        let svc = DictEntryService {
            state: state_bare(),
        };
        let err = svc
            .create(Request::new(CreateDictEntryRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        let state = Script::new().q([de_row(4, 5)]).state();
        let svc = DictEntryService {
            state: Arc::clone(&state),
        };
        svc.create(Request::new(CreateDictEntryRequest { data: de_data() }))
            .await
            .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 1);
        assert!(
            log[0].starts_with("INSERT INTO \"sys_dict_entries\""),
            "{}",
            log[0]
        );
        let svc = DictEntryService {
            state: state_bare(),
        };
        let err = svc
            .create(Request::new(CreateDictEntryRequest { data: de_data() }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn update_patches_the_present_fields() {
        let state = Script::new().q([de_row(1, 5)]).q([de_row(1, 5)]).state();
        let svc = DictEntryService {
            state: Arc::clone(&state),
        };
        svc.update(Request::new(UpdateDictEntryRequest {
            id: 1,
            data: Some(DictEntry {
                entry_value: Some("new".into()),
                numeric_value: Some(9),
                is_enabled: Some(false),
                sort_order: Some(2),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(
            log[1].starts_with("UPDATE \"sys_dict_entries\""),
            "{}",
            log[1]
        );
        assert!(log[1].contains("\"entry_value\""), "{}", log[1]);

        // A missing row is not found.
        let svc = DictEntryService {
            state: Script::new().none().state(),
        };
        let err = svc
            .update(Request::new(UpdateDictEntryRequest {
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
        let svc = DictEntryService {
            state: Arc::clone(&state),
        };
        svc.delete(Request::new(DeleteDictEntryRequest { ids: vec![1, 2] }))
            .await
            .unwrap();
        assert!(sql_log(&state.db)[0].starts_with("DELETE FROM \"sys_dict_entries\""));
        let svc = DictEntryService {
            state: state_bare(),
        };
        let err = svc
            .delete(Request::new(DeleteDictEntryRequest { ids: vec![1] }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
