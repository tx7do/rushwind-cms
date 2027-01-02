//! The language service (language_service.go).

use std::sync::Arc;

use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter, Set};
use tonic::{Request, Response, Status};

use crate::state::{bad, db_status, not_found, AppState};
use store::entities::sys_languages;
use store::paging::fetch_paged;

fn language_proto(r: sys_languages::Model) -> proto::proto::dict::service::v1::Language {
    proto::proto::dict::service::v1::Language {
        id: Some(r.id),
        language_code: r.language_code,
        language_name: r.language_name,
        native_name: r.native_name,
        is_default: r.is_default,
        is_enabled: r.is_enabled,
        sort_order: r.sort_order.map(|v| v as u32),
        created_by: r.created_by,
        updated_by: r.updated_by,
        created_at: r.created_at.and_then(crate::state::ts_to_proto),
        updated_at: r.updated_at.and_then(crate::state::ts_to_proto),
        ..Default::default()
    }
}

pub struct LanguageService {
    pub state: Arc<AppState>,
}

#[async_trait::async_trait]
impl proto::proto::dict::service::v1::language_service_server::LanguageService for LanguageService {
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<proto::proto::dict::service::v1::ListLanguageResponse>, Status> {
        let (rows, total) = fetch_paged(
            &self.state.db,
            sys_languages::Entity::find(),
            &request.into_inner(),
        )
        .await
        .map_err(|e| Status::internal(e.message))?;
        Ok(Response::new(
            proto::proto::dict::service::v1::ListLanguageResponse {
                items: rows.into_iter().map(language_proto).collect(),
                total: total as i64,
            },
        ))
    }

    async fn count(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<proto::proto::dict::service::v1::CountLanguageResponse>, Status> {
        let total = sys_languages::Entity::find()
            .count(&self.state.db)
            .await
            .map_err(db_status)?;
        let _ = request;
        Ok(Response::new(
            proto::proto::dict::service::v1::CountLanguageResponse {
                count: total as i64,
            },
        ))
    }

    async fn get(
        &self,
        request: Request<proto::proto::dict::service::v1::GetLanguageRequest>,
    ) -> Result<Response<proto::proto::dict::service::v1::Language>, Status> {
        let req = request.into_inner();
        use proto::proto::dict::service::v1::get_language_request::QueryBy;
        let row = match req.query_by {
            Some(QueryBy::Id(id)) => {
                sys_languages::Entity::find_by_id(id)
                    .one(&self.state.db)
                    .await
            }
            Some(QueryBy::Code(code)) => {
                sys_languages::Entity::find()
                    .filter(sys_languages::Column::LanguageCode.eq(code))
                    .one(&self.state.db)
                    .await
            }
            None => return Err(bad("query_by required")),
        }
        .map_err(db_status)?
        .ok_or_else(|| not_found("language"))?;
        Ok(Response::new(language_proto(row)))
    }

    async fn create(
        &self,
        request: Request<proto::proto::dict::service::v1::CreateLanguageRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        sys_languages::ActiveModel {
            language_code: Set(Some(data.language_code.unwrap_or_default())),
            language_name: Set(Some(data.language_name.unwrap_or_default())),
            native_name: Set(data.native_name),
            is_default: Set(data.is_default.or(Some(false))),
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

    async fn batch_create(
        &self,
        request: Request<proto::proto::dict::service::v1::BatchCreateLanguagesRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        for data in req.items {
            sys_languages::ActiveModel {
                language_code: Set(Some(data.language_code.unwrap_or_default())),
                language_name: Set(Some(data.language_name.unwrap_or_default())),
                native_name: Set(data.native_name),
                is_default: Set(data.is_default.or(Some(false))),
                is_enabled: Set(data.is_enabled.or(Some(true))),
                sort_order: Set(data.sort_order.map(|v| v as i64)),
                created_at: Set(Some(store::now())),
                updated_at: Set(Some(store::now())),
                ..Default::default()
            }
            .insert(&self.state.db)
            .await
            .map_err(db_status)?;
        }
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn update(
        &self,
        request: Request<proto::proto::dict::service::v1::UpdateLanguageRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let row = sys_languages::Entity::find_by_id(req.id)
            .one(&self.state.db)
            .await
            .map_err(db_status)?
            .ok_or_else(|| not_found("language"))?;
        let mut a: sys_languages::ActiveModel = row.into();
        if let Some(data) = req.data {
            if let Some(v) = data.language_code {
                a.language_code = Set(Some(v));
            }
            if let Some(v) = data.language_name {
                a.language_name = Set(Some(v));
            }
            if let Some(v) = data.native_name {
                a.native_name = Set(Some(v));
            }
            if let Some(v) = data.is_default {
                a.is_default = Set(Some(v));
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
        request: Request<proto::proto::dict::service::v1::DeleteLanguageRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(proto::proto::dict::service::v1::delete_language_request::QueryBy::Id(id)) =
            req.query_by
        else {
            return Err(bad("query_by required"));
        };
        language_repo::delete_languages(&self.state.db, id).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }
}
use crate::data::language_repo;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use proto::proto::dict::service::v1::delete_language_request::QueryBy;
    use proto::proto::dict::service::v1::get_language_request::QueryBy as GetBy;
    use proto::proto::dict::service::v1::language_service_server::LanguageService as _;
    use proto::proto::dict::service::v1::{
        BatchCreateLanguagesRequest, CreateLanguageRequest, DeleteLanguageRequest,
        GetLanguageRequest, UpdateLanguageRequest,
    };
    use proto::proto::pagination::PagingRequest;
    use std::sync::Arc;

    fn row() -> sys_languages::Model {
        sys_languages::Model {
            id: 3,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: Some(1),
            updated_by: None,
            deleted_by: None,
            sort_order: Some(5),
            is_enabled: Some(true),
            language_code: Some("zh-CN".into()),
            language_name: Some("简体中文".into()),
            native_name: None,
            is_default: Some(true),
        }
    }

    fn language_data() -> Option<proto::proto::dict::service::v1::Language> {
        Some(proto::proto::dict::service::v1::Language {
            language_code: Some("en".into()),
            language_name: Some("English".into()),
            sort_order: Some(2),
            ..Default::default()
        })
    }

    #[tokio::test]
    async fn list_maps_the_paged_rows_and_their_total() {
        let state = Script::new().q([count_row(1)]).q([row()]).state();
        let svc = LanguageService {
            state: Arc::clone(&state),
        };
        let resp = svc
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.total, 1);
        assert_eq!(resp.items.len(), 1);
        let item = &resp.items[0];
        assert_eq!(item.id, Some(3));
        assert_eq!(item.language_code.as_deref(), Some("zh-CN"));
        assert_eq!(item.sort_order, Some(5));
        assert!(item.is_default.unwrap());
        // The count precedes the page select.
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[0].contains("COUNT(*)"), "{}", log[0]);
        assert!(log[1].starts_with("SELECT"), "{}", log[1]);
        // The page query failing answers Internal.
        let svc = LanguageService {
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
        let svc = LanguageService {
            state: Script::new().q([count_row(7)]).state(),
        };
        let resp = svc
            .count(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.count, 7);
        // The aggregate failing answers Internal.
        let svc = LanguageService {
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
            Request::new(GetLanguageRequest {
                query_by: q,
                ..Default::default()
            })
        };

        let svc = LanguageService {
            state: Script::new().q([row()]).state(),
        };
        let got = svc.get(req(Some(GetBy::Id(3)))).await.unwrap().into_inner();
        assert_eq!(got.id, Some(3));
        // The by-code lookup rides the language-code column.
        let state = Script::new().q([row()]).state();
        let svc = LanguageService {
            state: Arc::clone(&state),
        };
        svc.get(req(Some(GetBy::Code("zh-CN".into()))))
            .await
            .unwrap();
        let log = sql_log(&state.db);
        assert!(log[0].contains(r#""language_code""#), "{}", log[0]);
        // No discriminator: a bad request.
        let svc = LanguageService {
            state: state_bare(),
        };
        let err = svc.get(req(None)).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required")
        );
        // A miss is the not-found answer.
        let svc = LanguageService {
            state: Script::new().none().state(),
        };
        let err = svc.get(req(Some(GetBy::Id(9)))).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn create_inserts_and_requires_the_data() {
        let svc = LanguageService {
            state: state_bare(),
        };
        let err = svc
            .create(Request::new(CreateLanguageRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        // The insert answers through RETURNING (the PostgreSQL dialect).
        let state = Script::new().q([row()]).state();
        let svc = LanguageService {
            state: Arc::clone(&state),
        };
        svc.create(Request::new(CreateLanguageRequest {
            data: language_data(),
        }))
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 1);
        assert!(
            log[0].starts_with("INSERT INTO \"sys_languages\""),
            "{}",
            log[0]
        );
        // A failing insert surfaces as Internal.
        let svc = LanguageService {
            state: state_bare(),
        };
        let err = svc
            .create(Request::new(CreateLanguageRequest {
                data: language_data(),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn batch_create_inserts_each_item() {
        let state = Script::new().q([row()]).q([row()]).state();
        let svc = LanguageService {
            state: Arc::clone(&state),
        };
        svc.batch_create(Request::new(BatchCreateLanguagesRequest {
            items: vec![language_data().unwrap(), language_data().unwrap()],
        }))
        .await
        .unwrap();
        assert_eq!(sql_log(&state.db).len(), 2);
        // An empty batch writes nothing.
        let state = Script::new().state();
        let svc = LanguageService {
            state: Arc::clone(&state),
        };
        svc.batch_create(Request::new(BatchCreateLanguagesRequest { items: vec![] }))
            .await
            .unwrap();
        assert!(sql_log(&state.db).is_empty());
    }

    #[tokio::test]
    async fn update_patches_the_present_fields() {
        let state = Script::new().q([row()]).q([row()]).state();
        let svc = LanguageService {
            state: Arc::clone(&state),
        };
        svc.update(Request::new(UpdateLanguageRequest {
            id: 3,
            data: Some(proto::proto::dict::service::v1::Language {
                language_name: Some("Chinese".into()),
                native_name: Some("中文".into()),
                is_default: Some(true),
                is_enabled: Some(false),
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
            log[0].contains(r#"WHERE "sys_languages"."id" = $1"#),
            "{}",
            log[0]
        );
        assert!(log[1].starts_with("UPDATE \"sys_languages\""), "{}", log[1]);
        assert!(log[1].contains("\"language_name\""), "{}", log[1]);

        // No data: still the timestamp-only write.
        let state = Script::new().q([row()]).q([row()]).state();
        let svc = LanguageService {
            state: Arc::clone(&state),
        };
        svc.update(Request::new(UpdateLanguageRequest {
            id: 3,
            data: None,
            ..Default::default()
        }))
        .await
        .unwrap();
        assert_eq!(sql_log(&state.db).len(), 2);

        // A missing row is not found.
        let svc = LanguageService {
            state: Script::new().none().state(),
        };
        let err = svc
            .update(Request::new(UpdateLanguageRequest {
                id: 3,
                data: None,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn delete_requires_the_id_discriminator() {
        let svc = LanguageService {
            state: state_bare(),
        };
        let err = svc
            .delete(Request::new(DeleteLanguageRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "query_by required");

        let state = Script::new().exec(1).state();
        let svc = LanguageService {
            state: Arc::clone(&state),
        };
        svc.delete(Request::new(DeleteLanguageRequest {
            query_by: Some(QueryBy::Id(3)),
        }))
        .await
        .unwrap();
        assert!(sql_log(&state.db)[0].starts_with("DELETE FROM \"sys_languages\""));
        // The statement failing surfaces as Internal.
        let svc = LanguageService {
            state: state_bare(),
        };
        let err = svc
            .delete(Request::new(DeleteLanguageRequest {
                query_by: Some(QueryBy::Id(3)),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
