//! The site service (site_service.go).

use std::sync::Arc;

use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use tonic::{Request, Response, Status};

use crate::state::{bad, db_status, not_found, ts_to_proto, AppState};
use store::entities::sites;
use store::paging::fetch_paged;

use proto::proto::site::service::v1 as sitev1;

// ── Site ─────────────────────────────────────────────────────────────

/// The enum-name ↔ number bridges the varchar columns carry.
pub(crate) fn link_type_num(name: &str) -> Option<i32> {
    Some(match name {
        "URL" => 1,
        "PAGE" => 2,
        "POST" => 3,
        "CATEGORY" => 4,
        "TAG" => 5,
        _ => return None,
    })
}

pub(crate) fn link_type_name(v: i32) -> Option<String> {
    Some(
        match v {
            1 => "URL",
            2 => "PAGE",
            3 => "POST",
            4 => "CATEGORY",
            5 => "TAG",
            _ => return None,
        }
        .to_string(),
    )
}

pub(crate) fn location_num(name: &str) -> Option<i32> {
    Some(match name {
        "HEADER" => 1,
        "FOOTER" => 2,
        "SIDEBAR" => 3,
        _ => return None,
    })
}

pub(crate) fn location_name(v: i32) -> Option<String> {
    Some(
        match v {
            1 => "HEADER",
            2 => "FOOTER",
            3 => "SIDEBAR",
            _ => return None,
        }
        .to_string(),
    )
}

/// The status column rides the proto enum value names both ways — the
/// golden schema stores what the reference's ent enum defines
/// (`SITE_STATUS_ACTIVE` / …), and the reference's EnumTypeConverter
/// pairs the two directions.
fn site_status_num(name: Option<&str>) -> Option<i32> {
    name.and_then(sitev1::site::Status::from_str_name)
        .map(|e| e as i32)
}

fn site_proto(r: sites::Model) -> sitev1::Site {
    sitev1::Site {
        id: Some(r.id),
        tenant_id: r.tenant_id,
        name: r.name,
        slug: r.slug,
        domain: r.domain,
        alternate_domains: r
            .alternate_domains
            .and_then(|j| serde_json::from_value::<Vec<String>>(j).ok())
            .unwrap_or_default(),
        is_default: r.is_default,
        status: site_status_num(r.status.as_deref()),
        default_locale: r.default_locale,
        template: r.template,
        theme: r.theme,
        created_at: r.created_at.and_then(ts_to_proto),
        updated_at: r.updated_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

pub struct SiteService {
    pub state: Arc<AppState>,
}

#[async_trait::async_trait]
impl sitev1::site_service_server::SiteService for SiteService {
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<sitev1::ListSiteResponse>, Status> {
        let (rows, total) =
            fetch_paged(&self.state.db, sites::Entity::find(), &request.into_inner())
                .await
                .map_err(|e| Status::internal(e.message))?;
        Ok(Response::new(sitev1::ListSiteResponse {
            items: rows.into_iter().map(site_proto).collect(),
            total: total as i64,
        }))
    }

    async fn get(
        &self,
        request: Request<sitev1::GetSiteRequest>,
    ) -> Result<Response<sitev1::Site>, Status> {
        let req = request.into_inner();
        let id = req.id;
        let row = site_repo::sites_by_id(&self.state.db, id).await?;
        Ok(Response::new(site_proto(row)))
    }

    async fn get_site_by_domain(
        &self,
        request: Request<sitev1::GetSiteByDomainRequest>,
    ) -> Result<Response<sitev1::Site>, Status> {
        let req = request.into_inner();
        let row = sites::Entity::find()
            .filter(sites::Column::Domain.eq(req.domain))
            .one(&self.state.db)
            .await
            .map_err(db_status)?
            .ok_or_else(|| not_found("site"))?;
        Ok(Response::new(site_proto(row)))
    }

    async fn create(
        &self,
        request: Request<sitev1::CreateSiteRequest>,
    ) -> Result<Response<sitev1::Site>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("data required"));
        };
        let now = store::now();
        let row = sites::ActiveModel {
            tenant_id: Set(data.tenant_id),
            name: Set(data.name),
            slug: Set(data.slug),
            domain: Set(data.domain),
            alternate_domains: Set((!data.alternate_domains.is_empty())
                .then(|| serde_json::to_value(&data.alternate_domains).ok())
                .flatten()),
            is_default: Set(data.is_default),
            // The reference's ent enum default (SITE_STATUS_ACTIVE) — the
            // proto value name the golden schema stores.
            status: Set(Some("SITE_STATUS_ACTIVE".to_string())),
            default_locale: Set(data.default_locale),
            template: Set(data.template),
            theme: Set(data.theme),
            created_at: Set(Some(now)),
            updated_at: Set(Some(now)),
            ..Default::default()
        }
        .insert(&self.state.db)
        .await
        .map_err(db_status)?;
        Ok(Response::new(site_proto(row)))
    }

    async fn update(
        &self,
        request: Request<sitev1::UpdateSiteRequest>,
    ) -> Result<Response<sitev1::Site>, Status> {
        let req = request.into_inner();
        let row = sites::Entity::find_by_id(req.id)
            .one(&self.state.db)
            .await
            .map_err(db_status)?
            .ok_or_else(|| not_found("site"))?;
        let mut a: sites::ActiveModel = row.into();
        if let Some(data) = req.data {
            if let Some(v) = data.name {
                a.name = Set(Some(v));
            }
            if let Some(v) = data.slug {
                a.slug = Set(Some(v));
            }
            if let Some(v) = data.domain {
                a.domain = Set(Some(v));
            }
            if let Some(v) = data.default_locale {
                a.default_locale = Set(Some(v));
            }
            if let Some(v) = data.template {
                a.template = Set(Some(v));
            }
            if let Some(v) = data.theme {
                a.theme = Set(Some(v));
            }
            if let Some(v) = data.is_default {
                a.is_default = Set(Some(v));
            }
        }
        a.updated_at = Set(Some(store::now()));
        let row = a.update(&self.state.db).await.map_err(db_status)?;
        Ok(Response::new(site_proto(row)))
    }

    async fn delete(
        &self,
        request: Request<sitev1::DeleteSiteRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(sitev1::delete_site_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        site_repo::delete_sites(&self.state.db, id).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }
}
use crate::data::site_repo;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn link_and_location_bridges_round_trip_the_varchar_names() {
        for (name, num) in [
            ("URL", 1),
            ("PAGE", 2),
            ("POST", 3),
            ("CATEGORY", 4),
            ("TAG", 5),
        ] {
            assert_eq!(link_type_num(name), Some(num), "{name}");
            assert_eq!(link_type_name(num).as_deref(), Some(name), "{num}");
        }
        for (name, num) in [("HEADER", 1), ("FOOTER", 2), ("SIDEBAR", 3)] {
            assert_eq!(location_num(name), Some(num), "{name}");
            assert_eq!(location_name(num).as_deref(), Some(name), "{num}");
        }
        // The names are the enum-value spellings — case-sensitive — and
        // the unspecified ordinal has no storage name.
        for unknown in ["url", "Url", ""] {
            assert_eq!(link_type_num(unknown), None, "{unknown:?}");
            assert_eq!(location_num(unknown), None, "{unknown:?}");
        }
        for v in [-1, 0, 6, 99] {
            assert_eq!(link_type_name(v), None, "{v}");
        }
        for v in [-1, 0, 4, 99] {
            assert_eq!(location_name(v), None, "{v}");
        }
    }

    /// A site row; `status` is the column's raw varchar.
    fn site(alternate_domains: Option<sea_orm::JsonValue>, status: Option<&str>) -> sites::Model {
        sites::Model {
            id: 5,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            tenant_id: Some(2),
            name: Some("主站".into()),
            slug: Some("main".into()),
            domain: Some("example.com".into()),
            alternate_domains,
            is_default: Some(true),
            status: status.map(str::to_string),
            default_locale: Some("zh-CN".into()),
            template: None,
            theme: None,
        }
    }

    #[test]
    fn site_proto_reads_the_alternate_domain_list() {
        let p = site_proto(site(
            Some(serde_json::json!(["a.com", "b.com"])),
            Some("SITE_STATUS_ACTIVE"),
        ));
        assert_eq!(p.id, Some(5));
        assert_eq!(p.tenant_id, Some(2));
        assert_eq!(p.name.as_deref(), Some("主站"));
        assert_eq!(p.slug.as_deref(), Some("main"));
        assert_eq!(p.domain.as_deref(), Some("example.com"));
        assert_eq!(p.alternate_domains, ["a.com", "b.com"]);
        assert_eq!(p.is_default, Some(true));
        assert_eq!(p.default_locale.as_deref(), Some("zh-CN"));
        // The status parses the stored proto enum value name.
        assert_eq!(p.status, Some(1));

        // An absent or malformed list reads as empty — never a failure.
        assert!(site_proto(site(None, None)).alternate_domains.is_empty());
        assert!(site_proto(site(Some(serde_json::json!("a.com")), None))
            .alternate_domains
            .is_empty());
        assert!(site_proto(site(Some(serde_json::json!([1, 2])), None))
            .alternate_domains
            .is_empty());
        assert!(site_proto(site(Some(serde_json::json!(null)), None))
            .alternate_domains
            .is_empty());
        assert_eq!(site_proto(site(None, None)).status, None);
    }

    #[test]
    fn the_status_column_parses_the_proto_enum_names() {
        // Every declared member reads its own ordinal — the demo seed
        // stores exactly these names.
        assert_eq!(
            site_status_num(Some("SITE_STATUS_ACTIVE")),
            Some(sitev1::site::Status::SiteStatusActive as i32)
        );
        assert_eq!(
            site_status_num(Some("SITE_STATUS_INACTIVE")),
            Some(sitev1::site::Status::SiteStatusInactive as i32)
        );
        assert_eq!(
            site_status_num(Some("SITE_STATUS_MAINTENANCE")),
            Some(sitev1::site::Status::SiteStatusMaintenance as i32)
        );
        // Foreign labels — including the "ON" the pre-fix writer stored —
        // read as absent, never as the active ordinal.
        for junk in ["", "ON", "ACTIVE", "site_status_active"] {
            assert_eq!(site_status_num(Some(junk)), None, "{junk}");
        }
        assert_eq!(site_status_num(None), None);
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use proto::proto::pagination::PagingRequest;
    use sitev1::delete_site_request::QueryBy as DeleteBy;
    use sitev1::site_service_server::SiteService as _;
    use sitev1::{
        CreateSiteRequest, DeleteSiteRequest, GetSiteByDomainRequest, GetSiteRequest, Site,
        UpdateSiteRequest,
    };

    /// A site row; `alternate_domains` and `status` are the columns the
    /// create face writes.
    fn site(alternate_domains: Option<sea_orm::JsonValue>, status: Option<&str>) -> sites::Model {
        sites::Model {
            id: 5,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            tenant_id: Some(2),
            name: Some("主站".into()),
            slug: Some("main".into()),
            domain: Some("example.com".into()),
            alternate_domains,
            is_default: Some(true),
            status: status.map(str::to_string),
            default_locale: Some("zh-CN".into()),
            template: None,
            theme: None,
        }
    }

    fn svc_of(state: &Arc<AppState>) -> SiteService {
        SiteService {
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
        let state = Script::new()
            .q([count_row(1)])
            .q([site(None, Some("SITE_STATUS_ACTIVE"))])
            .state();
        let resp = svc_of(&state)
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!((resp.items.len(), resp.total), (1, 1));
        assert_eq!(resp.items[0].id, Some(5));
        assert_eq!(sql_log(&state.db).len(), 2, "count then page");
        let err = svc_of(&Script::new().q([count_row(1)]).q_err(db_err()).state())
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);

        let state = Script::new().q([site(None, None)]).state();
        let got = svc_of(&state)
            .get(Request::new(GetSiteRequest {
                id: 5,
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(5));
        assert!(sql_log(&state.db)[0].contains(r#""sites"."id" = $1"#));
        let err = svc_of(&Script::new().none().state())
            .get(Request::new(GetSiteRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::NotFound, "sites not found")
        );
        let err = svc_of(&state_bare())
            .get(Request::new(GetSiteRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn get_site_by_domain_matches_the_exact_domain() {
        let req = Request::new(GetSiteByDomainRequest {
            domain: "example.com".into(),
            ..Default::default()
        });
        let state = Script::new().q([site(None, None)]).state();
        let got = svc_of(&state)
            .get_site_by_domain(req)
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.domain.as_deref(), Some("example.com"));
        assert!(
            sql_log(&state.db)[0].contains(r#""sites"."domain" = $1"#),
            "the lookup rides the domain column"
        );
        let err = svc_of(&Script::new().none().state())
            .get_site_by_domain(Request::new(GetSiteByDomainRequest::default()))
            .await
            .unwrap_err();
        assert_eq!((err.code(), err.message()), (tonic::Code::NotFound, "site"));
        let err = svc_of(&state_bare())
            .get_site_by_domain(Request::new(GetSiteByDomainRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn create_inserts_the_active_site() {
        let svc = svc_of(&state_bare());
        let err = svc
            .create(Request::new(CreateSiteRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        let state = Script::new()
            .q([site(
                Some(serde_json::json!(["a.com"])),
                Some("SITE_STATUS_ACTIVE"),
            )])
            .state();
        let created = svc_of(&state)
            .create(Request::new(CreateSiteRequest {
                data: Some(Site {
                    name: Some("主站".into()),
                    slug: Some("main".into()),
                    domain: Some("example.com".into()),
                    alternate_domains: vec!["a.com".into()],
                    is_default: Some(true),
                    ..Default::default()
                }),
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(created.id, Some(5));
        assert_eq!(created.alternate_domains, ["a.com"]);
        let stmts = statements(&state.db);
        assert_eq!(stmts.len(), 1);
        assert!(
            stmts[0].0.starts_with("INSERT INTO \"sites\""),
            "{}",
            stmts[0].0
        );
        // The reference's default status is the active enum name.
        assert!(
            has_string(&stmts[0].1, |s| s == "SITE_STATUS_ACTIVE"),
            "{:?}",
            stmts[0].1
        );
        // An empty alternate list inserts fine as well (stored as NULL).
        let state = Script::new().q([site(None, None)]).state();
        svc_of(&state)
            .create(Request::new(CreateSiteRequest {
                data: Some(Site::default()),
            }))
            .await
            .unwrap();
        assert_eq!(sql_log(&state.db).len(), 1);
        // A failing insert surfaces as Internal.
        let err = svc
            .create(Request::new(CreateSiteRequest {
                data: Some(Site::default()),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn update_patches_every_present_field() {
        let svc = svc_of(&Script::new().none().state());
        let err = svc
            .update(Request::new(UpdateSiteRequest::default()))
            .await
            .unwrap_err();
        assert_eq!((err.code(), err.message()), (tonic::Code::NotFound, "site"));

        let state = Script::new()
            .q([site(None, None)])
            .q([site(None, None)])
            .state();
        let updated = svc_of(&state)
            .update(Request::new(UpdateSiteRequest {
                id: 5,
                data: Some(Site {
                    name: Some("新站".into()),
                    slug: Some("new".into()),
                    domain: Some("new.example.com".into()),
                    default_locale: Some("en".into()),
                    template: Some("t".into()),
                    theme: Some("dark".into()),
                    is_default: Some(false),
                    ..Default::default()
                }),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(updated.id, Some(5));
        let stmts = statements(&state.db);
        assert_eq!(stmts.len(), 2);
        assert!(stmts[1].0.starts_with("UPDATE \"sites\""), "{}", stmts[1].0);
        for column in [
            "\"name\" = ",
            "\"slug\" = ",
            "\"domain\" = ",
            "\"default_locale\" = ",
            "\"template\" = ",
            "\"theme\" = ",
            "\"is_default\" = ",
            "\"updated_at\" = ",
        ] {
            assert!(
                stmts[1].0.contains(column),
                "{column:?} missing from {}",
                stmts[1].0
            );
        }
        // The alternate-domain list and the status are not patchable here.
        for column in ["\"alternate_domains\" = ", "\"status\" = "] {
            assert!(
                !stmts[1].0.contains(column),
                "{column:?} unexpected in {}",
                stmts[1].0
            );
        }
        // No data: the timestamp-only write.
        let state = Script::new()
            .q([site(None, None)])
            .q([site(None, None)])
            .state();
        svc_of(&state)
            .update(Request::new(UpdateSiteRequest {
                id: 5,
                ..Default::default()
            }))
            .await
            .unwrap();
        assert_eq!(sql_log(&state.db).len(), 2);
        // A failing write surfaces as Internal.
        let err = svc_of(&Script::new().q([site(None, None)]).state())
            .update(Request::new(UpdateSiteRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn delete_requires_the_id_discriminator() {
        let svc = svc_of(&state_bare());
        let err = svc
            .delete(Request::new(DeleteSiteRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required")
        );
        let state = Script::new().exec(1).state();
        svc_of(&state)
            .delete(Request::new(DeleteSiteRequest {
                query_by: Some(DeleteBy::Id(5)),
            }))
            .await
            .unwrap();
        assert!(sql_log(&state.db)[0].starts_with("DELETE FROM \"sites\""));
        let err = svc
            .delete(Request::new(DeleteSiteRequest {
                query_by: Some(DeleteBy::Id(5)),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
