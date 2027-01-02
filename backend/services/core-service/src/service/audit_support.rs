//! Shared machinery of the five audit-log services: the impl-stamping
//! macro (no Go counterpart — the package-level helpers of the
//! reference's audit service files). The varchar enum columns of the
//! audit tables ride their proto enum value names — the golden schema
//! stores what the reference's ent enums define — so every family keeps
//! its own name/ordinal converters beside its mapper (the reference's
//! EnumTypeConverter pairs).

macro_rules! audit_impl {
    ($svc:ident, $server_mod:ident, $trait_:ident, $entity:ident, $proto:ident,
     $list_resp:ident, $get_req:ident, $get_req_mod:ident, $mapper:ident,
     $create_req:ident, $insert:ident) => {
        pub struct $svc {
            pub state: std::sync::Arc<crate::state::AppState>,
        }

        #[async_trait::async_trait]
        impl proto::proto::audit::service::v1::$server_mod::$trait_ for $svc {
            async fn list(
                &self,
                request: Request<proto::proto::pagination::PagingRequest>,
            ) -> Result<Response<proto::proto::audit::service::v1::$list_resp>, Status> {
                let (rows, total) = fetch_paged(
                    &self.state.db,
                    store::entities::$entity::Entity::find(),
                    &request.into_inner(),
                )
                .await
                .map_err(|e| Status::internal(e.message))?;
                Ok(Response::new(
                    proto::proto::audit::service::v1::$list_resp {
                        items: rows.into_iter().map($mapper).collect(),
                        total: total as i64,
                    },
                ))
            }

            async fn get(
                &self,
                request: Request<proto::proto::audit::service::v1::$get_req>,
            ) -> Result<Response<proto::proto::audit::service::v1::$proto>, Status> {
                let req = request.into_inner();
                let id = match req.query_by {
                    Some(q) => match q {
                        auditv1::$get_req_mod::QueryBy::Id(id) => id as i64,
                    },
                    None => return Err(bad("query_by required")),
                };
                let row = store::entities::$entity::Entity::find_by_id(id as i64)
                    .one(&self.state.db)
                    .await
                    .map_err(db_status)?
                    .ok_or_else(|| not_found("audit log"))?;
                Ok(Response::new($mapper(row)))
            }

            async fn create(
                &self,
                request: Request<proto::proto::audit::service::v1::$create_req>,
            ) -> Result<Response<pbjson_types::Empty>, Status> {
                let req = request.into_inner();
                let Some(data) = req.data else {
                    return Err(bad("data required"));
                };
                $insert(&self.state.db, data).await?;
                Ok(Response::new(pbjson_types::Empty {}))
            }
        }
    };
}

pub(crate) use audit_impl;

#[cfg(test)]
mod tests {
    use crate::state::{bad, db_status, not_found};
    use crate::test_support::{sql_log, state_bare, Script};
    use proto::proto::audit::service::v1 as auditv1;
    use proto::proto::pagination::PagingRequest;
    use sea_orm::EntityTrait as _;
    use std::sync::Arc;
    use store::paging::fetch_paged;
    use tonic::{Request, Response, Status};

    // The trait must be in scope for the macro-stamped face's methods.
    use auditv1::api_audit_log_service_server::ApiAuditLogService as _;

    // A local stamping of the shared macro over the api-audit family: the
    // generated faces are exercised end-to-end here so the macro's own
    // plumbing (list / get / create) is covered directly.
    fn probe_mapper(r: store::entities::sys_api_audit_logs::Model) -> auditv1::ApiAuditLog {
        auditv1::ApiAuditLog {
            id: Some(r.id),
            username: r.username,
            ..Default::default()
        }
    }

    audit_impl!(
        ApiAuditLogServiceProbe,
        api_audit_log_service_server,
        ApiAuditLogService,
        sys_api_audit_logs,
        ApiAuditLog,
        ListApiAuditLogResponse,
        GetApiAuditLogRequest,
        get_api_audit_log_request,
        probe_mapper,
        CreateApiAuditLogRequest,
        probe_insert
    );

    async fn probe_insert(
        db: &sea_orm::DatabaseConnection,
        _d: auditv1::ApiAuditLog,
    ) -> Result<(), Status> {
        // The write goes through a plain insert so the create face rides
        // the RETURNING queue like the real helpers.
        use sea_orm::ActiveModelTrait as _;
        use sea_orm::Set;
        store::entities::sys_api_audit_logs::ActiveModel {
            username: Set(Some("probe".into())),
            created_at: Set(Some(store::now())),
            ..Default::default()
        }
        .insert(db)
        .await
        .map_err(db_status)?;
        Ok(())
    }

    fn row(id: i64) -> store::entities::sys_api_audit_logs::Model {
        store::entities::sys_api_audit_logs::Model {
            id,
            created_at: None,
            tenant_id: None,
            user_id: None,
            username: Some(format!("u{id}")),
            source: None,
            ip_address: None,
            geo_location: None,
            device_info: None,
            referer: None,
            app_version: None,
            http_method: None,
            path: None,
            request_uri: None,
            api_module: None,
            api_operation: None,
            api_description: None,
            request_id: None,
            trace_id: None,
            span_id: None,
            latency_ms: None,
            success: None,
            status_code: None,
            reason: None,
            request_header: None,
            request_body: None,
            response: None,
            log_hash: None,
            signature: None,
        }
    }

    #[tokio::test]
    async fn the_macro_list_face_pages_and_maps() {
        let state = Script::new()
            .q([crate::test_support::count_row(1)])
            .q([row(1)])
            .state();
        let svc = ApiAuditLogServiceProbe {
            state: Arc::clone(&state),
        };
        let resp = svc
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.total, 1);
        assert_eq!(resp.items[0].id, Some(1));
        assert_eq!(resp.items[0].username.as_deref(), Some("u1"));
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[0].contains("COUNT(*)"), "{}", log[0]);
        assert!(log[1].contains("\"sys_api_audit_logs\""), "{}", log[1]);
        // The page query failing answers Internal.
        let svc = ApiAuditLogServiceProbe {
            state: Script::new().q_err(crate::test_support::db_err()).state(),
        };
        let err = svc
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn the_macro_get_face_validates_maps_and_misses() {
        let req = |q: Option<auditv1::get_api_audit_log_request::QueryBy>| {
            Request::new(auditv1::GetApiAuditLogRequest {
                query_by: q,
                ..Default::default()
            })
        };
        let svc = ApiAuditLogServiceProbe {
            state: Script::new().q([row(2)]).state(),
        };
        let got = svc
            .get(req(Some(auditv1::get_api_audit_log_request::QueryBy::Id(
                2,
            ))))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(2));

        // No discriminator: a bad request; a miss: not found.
        let svc = ApiAuditLogServiceProbe {
            state: state_bare(),
        };
        let err = svc.get(req(None)).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required")
        );
        let svc = ApiAuditLogServiceProbe {
            state: Script::new().none().state(),
        };
        let err = svc
            .get(req(Some(auditv1::get_api_audit_log_request::QueryBy::Id(
                9,
            ))))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn the_macro_create_face_requires_data_and_writes() {
        let svc = ApiAuditLogServiceProbe {
            state: state_bare(),
        };
        let err = svc
            .create(Request::new(auditv1::CreateApiAuditLogRequest {
                data: None,
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        let state = Script::new().q([row(3)]).state();
        let svc = ApiAuditLogServiceProbe {
            state: Arc::clone(&state),
        };
        svc.create(Request::new(auditv1::CreateApiAuditLogRequest {
            data: Some(auditv1::ApiAuditLog::default()),
        }))
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 1);
        assert!(
            log[0].starts_with("INSERT INTO \"sys_api_audit_logs\""),
            "{}",
            log[0]
        );
    }
}
