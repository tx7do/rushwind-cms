//! The site setting service (site_setting_service.go).

use std::sync::Arc;

use sea_orm::{ActiveModelTrait, EntityTrait, Set};
use tonic::{Request, Response, Status};

use crate::state::{bad, db_status, not_found, ts_to_proto, AppState};
use store::entities::site_settings;
use store::paging::fetch_paged;

use proto::proto::site::service::v1 as sitev1;

// ── SiteSetting ──────────────────────────────────────────────────────

fn site_setting_proto(r: site_settings::Model) -> sitev1::SiteSetting {
    sitev1::SiteSetting {
        id: Some(r.id),
        site_id: r.site_id,
        locale: r.locale,
        group: r.r#group,
        key: r.key,
        value: r.value,
        label: r.label,
        description: r.description,
        placeholder: r.placeholder,
        options: r
            .options
            .and_then(|j| serde_json::from_value(j).ok())
            .unwrap_or_default(),
        is_required: r.is_required,
        validation_regex: r.validation_regex,
        created_at: r.created_at.and_then(ts_to_proto),
        updated_at: r.updated_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

pub struct SiteSettingService {
    pub state: Arc<AppState>,
}

#[async_trait::async_trait]
impl sitev1::site_setting_service_server::SiteSettingService for SiteSettingService {
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<sitev1::ListSiteSettingResponse>, Status> {
        let (rows, total) = fetch_paged(
            &self.state.db,
            site_settings::Entity::find(),
            &request.into_inner(),
        )
        .await
        .map_err(|e| Status::internal(e.message))?;
        Ok(Response::new(sitev1::ListSiteSettingResponse {
            items: rows.into_iter().map(site_setting_proto).collect(),
            total: total as i64,
        }))
    }

    async fn get(
        &self,
        request: Request<sitev1::GetSiteSettingRequest>,
    ) -> Result<Response<sitev1::SiteSetting>, Status> {
        let req = request.into_inner();
        let id = req.id;
        let row = site_setting_repo::site_settings_by_id(&self.state.db, id).await?;
        Ok(Response::new(site_setting_proto(row)))
    }

    async fn create(
        &self,
        request: Request<sitev1::CreateSiteSettingRequest>,
    ) -> Result<Response<sitev1::SiteSetting>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        let row = site_settings::ActiveModel {
            site_id: Set(data.site_id),
            locale: Set(data.locale),
            group: Set(data.r#group),
            key: Set(Some(data.key.unwrap_or_default())),
            value: Set(data.value),
            label: Set(data.label),
            description: Set(data.description),
            placeholder: Set(data.placeholder),
            options: Set((!data.options.is_empty())
                .then(|| serde_json::to_value(&data.options).ok())
                .flatten()),
            is_required: Set(data.is_required),
            validation_regex: Set(data.validation_regex),
            created_at: Set(Some(store::now())),
            ..Default::default()
        }
        .insert(&self.state.db)
        .await
        .map_err(db_status)?;
        Ok(Response::new(site_setting_proto(row)))
    }

    async fn update(
        &self,
        request: Request<sitev1::UpdateSiteSettingRequest>,
    ) -> Result<Response<sitev1::SiteSetting>, Status> {
        let req = request.into_inner();
        let row = site_settings::Entity::find_by_id(req.id)
            .one(&self.state.db)
            .await
            .map_err(db_status)?
            .ok_or_else(|| not_found("site setting"))?;
        let mut a: site_settings::ActiveModel = row.into();
        if let Some(data) = req.data {
            if let Some(v) = data.value {
                a.value = Set(Some(v));
            }
            if let Some(v) = data.label {
                a.label = Set(Some(v));
            }
        }
        a.updated_at = Set(Some(store::now()));
        let row = a.update(&self.state.db).await.map_err(db_status)?;
        Ok(Response::new(site_setting_proto(row)))
    }

    async fn delete(
        &self,
        request: Request<sitev1::DeleteSiteSettingRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(sitev1::delete_site_setting_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        site_setting_repo::delete_site_settings(&self.state.db, id).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }
}
use crate::data::site_setting_repo;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use proto::proto::pagination::PagingRequest;
    use sitev1::delete_site_setting_request::QueryBy as DeleteBy;
    use sitev1::site_setting_service_server::SiteSettingService as _;
    use sitev1::{
        CreateSiteSettingRequest, DeleteSiteSettingRequest, GetSiteSettingRequest, SiteSetting,
        UpdateSiteSettingRequest,
    };
    use std::collections::HashMap;

    fn setting(id: i64, options: Option<sea_orm::JsonValue>) -> site_settings::Model {
        site_settings::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            tenant_id: None,
            site_id: Some(5),
            locale: Some("zh-CN".into()),
            group: Some("general".into()),
            key: Some(format!("key-{id}")),
            value: Some("v".into()),
            r#type: Some("SETTING_TYPE_TEXT".into()),
            label: Some("标签".into()),
            description: Some("d".into()),
            placeholder: Some("p".into()),
            options,
            is_required: Some(true),
            validation_regex: Some("^.*$".into()),
        }
    }

    fn svc_of(state: &Arc<AppState>) -> SiteSettingService {
        SiteSettingService {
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

    #[test]
    fn site_setting_proto_maps_the_options_map() {
        let p = site_setting_proto(setting(
            3,
            Some(serde_json::json!({"zh-CN": "中文", "en": "English"})),
        ));
        assert_eq!(p.id, Some(3));
        assert_eq!(p.site_id, Some(5));
        assert_eq!(p.key.as_deref(), Some("key-3"));
        assert_eq!(p.group.as_deref(), Some("general"));
        assert!(p.is_required.unwrap());
        assert_eq!(
            p.options,
            HashMap::from([
                ("zh-CN".to_string(), "中文".to_string()),
                ("en".into(), "English".into())
            ])
        );
        // Absent or malformed options read as empty — never a failure.
        for options in [
            None,
            Some(serde_json::json!("zh-CN")),
            Some(serde_json::json!(["zh-CN", "en"])),
            Some(serde_json::json!({"a": 1})),
            Some(serde_json::json!(null)),
        ] {
            assert!(
                site_setting_proto(site_settings::Model {
                    options: options.clone(),
                    ..setting(3, None)
                })
                .options
                .is_empty(),
                "{options:?}"
            );
        }
    }

    #[tokio::test]
    async fn list_and_get_read_the_rows() {
        let state = Script::new()
            .q([count_row(1)])
            .q([setting(3, None)])
            .state();
        let resp = svc_of(&state)
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!((resp.items.len(), resp.total), (1, 1));
        assert_eq!(resp.items[0].id, Some(3));
        assert_eq!(sql_log(&state.db).len(), 2, "count then page");
        let err = svc_of(&Script::new().q_err(db_err()).state())
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);

        let state = Script::new().q([setting(3, None)]).state();
        let got = svc_of(&state)
            .get(Request::new(GetSiteSettingRequest {
                id: 3,
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(3));
        assert!(sql_log(&state.db)[0].contains(r#""site_settings"."id" = $1"#));
        let err = svc_of(&Script::new().none().state())
            .get(Request::new(GetSiteSettingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "site settings not found")
        );
        let err = svc_of(&state_bare())
            .get(Request::new(GetSiteSettingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn create_inserts_the_row_and_serializes_the_options() {
        let svc = svc_of(&state_bare());
        let err = svc
            .create(Request::new(CreateSiteSettingRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        let state = Script::new().q([setting(3, None)]).state();
        let created = svc_of(&state)
            .create(Request::new(CreateSiteSettingRequest {
                data: Some(SiteSetting {
                    site_id: Some(5),
                    locale: Some("zh-CN".into()),
                    group: Some("general".into()),
                    key: Some("site_name".into()),
                    value: Some("RushWind".into()),
                    label: Some("站点名称".into()),
                    options: HashMap::from([("zh-CN".to_string(), "中文".to_string())]),
                    is_required: Some(true),
                    validation_regex: Some("^.*$".into()),
                    ..Default::default()
                }),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(created.id, Some(3));
        let stmts = statements(&state.db);
        assert_eq!(stmts.len(), 1);
        assert!(
            stmts[0].0.starts_with("INSERT INTO \"site_settings\""),
            "{}",
            stmts[0].0
        );
        assert!(stmts[0].0.contains("\"options\""), "{}", stmts[0].0);
        assert!(
            has_string(&stmts[0].1, |s| s == "site_name"),
            "{:?}",
            stmts[0].1
        );
        // A keyless payload stores the empty key; no options stores NULL.
        let state = Script::new().q([setting(3, None)]).state();
        svc_of(&state)
            .create(Request::new(CreateSiteSettingRequest {
                data: Some(SiteSetting::default()),
            }))
            .await
            .unwrap();
        let stmts = statements(&state.db);
        assert!(
            has_string(&stmts[0].1, |s| s.is_empty()),
            "{:?}",
            stmts[0].1
        );
        // A failing insert surfaces as Internal.
        let err = svc
            .create(Request::new(CreateSiteSettingRequest {
                data: Some(SiteSetting::default()),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn update_patches_the_value_and_the_label() {
        let svc = svc_of(&Script::new().none().state());
        let err = svc
            .update(Request::new(UpdateSiteSettingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "site setting"),
        );

        let state = Script::new()
            .q([setting(3, None)])
            .q([setting(3, None)])
            .state();
        svc_of(&state)
            .update(Request::new(UpdateSiteSettingRequest {
                id: 3,
                data: Some(SiteSetting {
                    value: Some("new".into()),
                    label: Some("新标签".into()),
                    description: Some("ignored".into()),
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .unwrap();
        let stmts = statements(&state.db);
        assert_eq!(stmts.len(), 2);
        assert!(
            stmts[1].0.starts_with("UPDATE \"site_settings\""),
            "{}",
            stmts[1].0
        );
        for column in ["\"value\" = ", "\"label\" = ", "\"updated_at\" = "] {
            assert!(
                stmts[1].0.contains(column),
                "{column:?} missing from {}",
                stmts[1].0
            );
        }
        // Only the value and the label are patchable.
        assert!(!stmts[1].0.contains("\"description\" = "), "{}", stmts[1].0);
        // No data: the timestamp-only write.
        let state = Script::new()
            .q([setting(3, None)])
            .q([setting(3, None)])
            .state();
        svc_of(&state)
            .update(Request::new(UpdateSiteSettingRequest {
                id: 3,
                ..Default::default()
            }))
            .await
            .unwrap();
        assert_eq!(sql_log(&state.db).len(), 2);
        // A failing write surfaces as Internal.
        let err = svc_of(&Script::new().q([setting(3, None)]).state())
            .update(Request::new(UpdateSiteSettingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn delete_requires_the_id_discriminator() {
        let svc = svc_of(&state_bare());
        let err = svc
            .delete(Request::new(DeleteSiteSettingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required")
        );
        let state = Script::new().exec(1).state();
        svc_of(&state)
            .delete(Request::new(DeleteSiteSettingRequest {
                query_by: Some(DeleteBy::Id(3)),
            }))
            .await
            .unwrap();
        assert!(
            sql_log(&state.db)[0].starts_with("DELETE FROM \"site_settings\""),
            "the delete is a plain exec"
        );
        let err = svc
            .delete(Request::new(DeleteSiteSettingRequest {
                query_by: Some(DeleteBy::Id(3)),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
