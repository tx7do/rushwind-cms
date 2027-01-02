//! The data-access-audit-log service (data_access_audit_log_service.go).

use sea_orm::EntityTrait as _;
use sea_orm::Set;
use tonic::{Request, Response, Status};

use crate::state::{bad, db_status, not_found, ts_to_proto};
use store::paging::fetch_paged;

use proto::proto::audit::service::v1 as auditv1;

use crate::service::audit_support::audit_impl;

// The varchar enum columns ride the proto enum value names on both
// sides — the golden schema stores what the reference's ent enums
// define, and the reference's EnumTypeConverter pairs the two
// directions.

fn data_access_audit_proto(
    r: store::entities::sys_data_access_audit_logs::Model,
) -> auditv1::DataAccessAuditLog {
    auditv1::DataAccessAuditLog {
        id: Some(r.id),
        tenant_id: r.tenant_id,
        user_id: r.user_id,
        username: r.username,
        ip_address: r.ip_address,
        request_id: r.request_id,
        data_source: r.data_source,
        table_name: r.table_name,
        data_id: r.data_id,
        access_type: access_type_num(r.access_type.as_deref()),
        sql_digest: r.sql_digest,
        affected_rows: r.affected_rows.map(|v| v as u32),
        latency_ms: r.latency_ms.map(|v| v as u32),
        success: r.success,
        sensitive_level: sensitive_level_num(r.sensitive_level.as_deref()),
        data_masked: r.data_masked,
        created_at: r.created_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

fn data_access_type_name(v: i32) -> Option<String> {
    // The zero ordinal is the UNSPECIFIED member — the reference's
    // ent enum never declares it, so it writes NULL like any
    // unknown value.
    if v == 0 {
        return None;
    }
    auditv1::data_access_audit_log::AccessType::try_from(v)
        .ok()
        .map(|e| e.as_str_name().to_string())
}

fn sensitive_level_name(v: i32) -> Option<String> {
    // The zero ordinal is the UNSPECIFIED member — the reference's
    // ent enum never declares it, so it writes NULL like any
    // unknown value.
    if v == 0 {
        return None;
    }
    auditv1::SensitiveLevel::try_from(v)
        .ok()
        .map(|e| e.as_str_name().to_string())
}

fn access_type_num(name: Option<&str>) -> Option<i32> {
    name.and_then(auditv1::data_access_audit_log::AccessType::from_str_name)
        .map(|e| e as i32)
}

fn sensitive_level_num(name: Option<&str>) -> Option<i32> {
    name.and_then(auditv1::SensitiveLevel::from_str_name)
        .map(|e| e as i32)
}

/// The old/new value text → the JSON column (valid JSON keeps its
/// shape; free text lands as a JSON string).
pub async fn insert_data_access_audit(
    db: &sea_orm::DatabaseConnection,
    d: auditv1::DataAccessAuditLog,
) -> Result<(), Status> {
    use sea_orm::ActiveModelTrait;
    store::entities::sys_data_access_audit_logs::ActiveModel {
        tenant_id: Set(d.tenant_id),
        user_id: Set(d.user_id),
        username: Set(d.username),
        ip_address: Set(d.ip_address),
        request_id: Set(d.request_id),
        data_source: Set(d.data_source),
        table_name: Set(d.table_name),
        data_id: Set(d.data_id),
        access_type: Set(d.access_type.and_then(data_access_type_name)),
        sql_digest: Set(d.sql_digest),
        sql_text: Set(d.sql_text),
        affected_rows: Set(d.affected_rows.map(|v| v as i64)),
        latency_ms: Set(d.latency_ms.map(|v| v as i64)),
        success: Set(d.success),
        sensitive_level: Set(d.sensitive_level.and_then(sensitive_level_name)),
        data_masked: Set(d.data_masked),
        masking_rules: Set(d.masking_rules),
        business_purpose: Set(d.business_purpose),
        data_category: Set(d.data_category),
        db_user: Set(d.db_user),
        log_hash: Set(d.log_hash),
        signature: Set(d.signature),
        created_at: Set(Some(store::now())),
        ..Default::default()
    }
    .insert(db)
    .await
    .map_err(db_status)?;
    Ok(())
}

audit_impl!(
    DataAccessAuditLogService,
    data_access_audit_log_service_server,
    DataAccessAuditLogService,
    sys_data_access_audit_logs,
    DataAccessAuditLog,
    ListDataAccessAuditLogResponse,
    GetDataAccessAuditLogRequest,
    get_data_access_audit_log_request,
    data_access_audit_proto,
    CreateDataAccessAuditLogRequest,
    insert_data_access_audit
);

#[cfg(test)]
mod tests {
    use super::*;

    /// Both enum columns ride the proto names on write and read — every
    /// declared member round-trips its own ordinal.
    #[test]
    fn the_enum_columns_round_trip_through_the_proto_names() {
        for v in [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 100] {
            let name = data_access_type_name(v).unwrap_or_else(|| panic!("access_type {v}"));
            assert_eq!(access_type_num(Some(&name)), Some(v), "{name}");
        }
        assert_eq!(data_access_type_name(1).as_deref(), Some("SELECT"));
        assert_eq!(data_access_type_name(6).as_deref(), Some("BULK_READ"));
        assert_eq!(data_access_type_name(9).as_deref(), Some("DDL_CREATE"));
        assert_eq!(data_access_type_name(100).as_deref(), Some("OTHER"));
        for v in 1..=4 {
            let name = sensitive_level_name(v).unwrap_or_else(|| panic!("level {v}"));
            assert_eq!(sensitive_level_num(Some(&name)), Some(v), "{name}");
        }
        // Unknown ordinals write NULL; foreign labels read absent.
        for v in [0, -1, 15, 99, 101] {
            assert_eq!(data_access_type_name(v), None, "{v}");
            assert_eq!(sensitive_level_name(v), None, "{v}");
        }
        for junk in ["", "select", "READ", "1"] {
            assert_eq!(access_type_num(Some(junk)), None, "{junk}");
            assert_eq!(sensitive_level_num(Some(junk)), None, "{junk}");
        }
        assert_eq!(access_type_num(None), None);
        assert_eq!(sensitive_level_num(None), None);
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use auditv1::data_access_audit_log_service_server::DataAccessAuditLogService as _;
    use auditv1::get_data_access_audit_log_request::QueryBy;
    use auditv1::{
        CreateDataAccessAuditLogRequest, DataAccessAuditLog, GetDataAccessAuditLogRequest,
    };
    use proto::proto::pagination::PagingRequest;
    use std::sync::Arc;

    fn dal_row(id: i64) -> store::entities::sys_data_access_audit_logs::Model {
        store::entities::sys_data_access_audit_logs::Model {
            id,
            created_at: None,
            tenant_id: Some(0),
            user_id: Some(7),
            username: Some("admin".into()),
            ip_address: Some("127.0.0.1".into()),
            geo_location: None,
            device_info: None,
            request_id: Some("req-1".into()),
            trace_id: None,
            data_source: Some("postgres".into()),
            table_name: Some("posts".into()),
            data_id: Some("3".into()),
            access_type: Some("SELECT".into()),
            sql_digest: None,
            sql_text: None,
            affected_rows: Some(3),
            latency_ms: Some(9),
            success: Some(true),
            sensitive_level: Some("SECRET".into()),
            data_masked: Some(false),
            masking_rules: None,
            business_purpose: None,
            data_category: None,
            db_user: None,
            log_hash: None,
            signature: None,
        }
    }

    #[test]
    fn data_access_audit_proto_maps_the_varchar_names_back_to_ordinals() {
        let got = data_access_audit_proto(dal_row(1));
        assert_eq!(got.id, Some(1));
        assert_eq!(got.access_type, Some(1));
        assert_eq!(got.sensitive_level, Some(4));
        assert_eq!(got.affected_rows, Some(3));
        assert_eq!(got.latency_ms, Some(9));
        assert_eq!(got.success, Some(true));
        assert_eq!(got.table_name.as_deref(), Some("posts"));

        // Foreign varchars read as absent.
        let mut junk = dal_row(2);
        junk.access_type = Some("read".into());
        junk.sensitive_level = Some("top_secret".into());
        let got = data_access_audit_proto(junk);
        assert_eq!(got.access_type, None);
        assert_eq!(got.sensitive_level, None);
    }

    #[tokio::test]
    async fn insert_data_access_audit_stamps_and_writes_the_row() {
        let state = Script::new().q([dal_row(1)]).state();
        insert_data_access_audit(
            &state.db,
            DataAccessAuditLog {
                access_type: Some(2),
                sensitive_level: Some(1),
                affected_rows: Some(5),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 1);
        assert!(
            log[0].starts_with("INSERT INTO \"sys_data_access_audit_logs\""),
            "{}",
            log[0]
        );
        // The write failing surfaces as Internal.
        let bare = state_bare();
        let err = insert_data_access_audit(&bare.db, DataAccessAuditLog::default())
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn list_maps_the_paged_rows_and_their_total() {
        let state = Script::new().q([count_row(1)]).q([dal_row(1)]).state();
        let svc = DataAccessAuditLogService {
            state: Arc::clone(&state),
        };
        let resp = svc
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.total, 1);
        assert_eq!(resp.items[0].id, Some(1));
        assert_eq!(resp.items[0].data_source.as_deref(), Some("postgres"));
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[0].contains("COUNT(*)"), "{}", log[0]);
        // The page query failing answers Internal.
        let svc = DataAccessAuditLogService {
            state: Script::new().q_err(db_err()).state(),
        };
        let err = svc
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn get_resolves_only_by_id() {
        let req = |q: Option<QueryBy>| {
            Request::new(GetDataAccessAuditLogRequest {
                query_by: q,
                ..Default::default()
            })
        };
        let svc = DataAccessAuditLogService {
            state: Script::new().q([dal_row(2)]).state(),
        };
        let got = svc
            .get(req(Some(QueryBy::Id(2))))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(2));

        let svc = DataAccessAuditLogService {
            state: state_bare(),
        };
        let err = svc.get(req(None)).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required")
        );
        let svc = DataAccessAuditLogService {
            state: Script::new().none().state(),
        };
        let err = svc.get(req(Some(QueryBy::Id(9)))).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn create_requires_the_data_and_writes() {
        let svc = DataAccessAuditLogService {
            state: state_bare(),
        };
        let err = svc
            .create(Request::new(CreateDataAccessAuditLogRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        let state = Script::new().q([dal_row(3)]).state();
        let svc = DataAccessAuditLogService {
            state: Arc::clone(&state),
        };
        svc.create(Request::new(CreateDataAccessAuditLogRequest {
            data: Some(DataAccessAuditLog {
                table_name: Some("users".into()),
                ..Default::default()
            }),
        }))
        .await
        .unwrap();
        assert_eq!(sql_log(&state.db).len(), 1);
    }
}
