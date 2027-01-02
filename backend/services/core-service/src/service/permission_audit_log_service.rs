//! The permission-audit-log service (permission_audit_log_service.go).

use sea_orm::EntityTrait as _;
use sea_orm::Set;
use tonic::{Request, Response, Status};

use crate::state::{bad, db_status, not_found, ts_to_proto};
use store::paging::fetch_paged;

use proto::proto::audit::service::v1 as auditv1;

use crate::service::audit_support::audit_impl;

// The action column rides the proto enum value names on both sides —
// the golden schema stores what the reference's ent enums define, and
// the reference's EnumTypeConverter pairs the two directions.

fn permission_audit_proto(
    r: store::entities::sys_permission_audit_logs::Model,
) -> auditv1::PermissionAuditLog {
    auditv1::PermissionAuditLog {
        id: Some(r.id),
        tenant_id: r.tenant_id,
        operator_id: r.operator_id,
        operator_name: r.operator_name,
        target_type: r.target_type,
        target_id: r.target_id,
        target_name: r.target_name,
        action: permission_action_num(r.action.as_deref()),
        old_value: r.old_value.and_then(|v| serde_json::to_string(&v).ok()),
        new_value: r.new_value.and_then(|v| serde_json::to_string(&v).ok()),
        ip_address: Some(r.ip_address),
        request_id: Some(r.request_id),
        reason: Some(r.reason),
        created_at: r.created_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

// The five service impls — one per audit family.

fn permission_action_name(v: i32) -> Option<String> {
    // The zero ordinal is the UNSPECIFIED member — the reference's
    // ent enum never declares it, so it writes NULL like any
    // unknown value.
    if v == 0 {
        return None;
    }
    auditv1::permission_audit_log::ActionType::try_from(v)
        .ok()
        .map(|e| e.as_str_name().to_string())
}

fn permission_action_num(name: Option<&str>) -> Option<i32> {
    name.and_then(auditv1::permission_audit_log::ActionType::from_str_name)
        .map(|e| e as i32)
}

/// The old/new value text → the JSON column (valid JSON keeps its
/// shape; free text lands as a JSON string).
fn audit_json_text(v: Option<String>) -> Option<serde_json::Value> {
    v.map(|v| serde_json::from_str(&v).unwrap_or(serde_json::Value::String(v.clone())))
}

/// Inserts one permission-audit row.
pub async fn insert_permission_audit(
    db: &sea_orm::DatabaseConnection,
    d: auditv1::PermissionAuditLog,
) -> Result<(), Status> {
    use sea_orm::ActiveModelTrait;
    store::entities::sys_permission_audit_logs::ActiveModel {
        tenant_id: Set(d.tenant_id),
        operator_id: Set(d.operator_id),
        target_type: Set(d.target_type),
        target_id: Set(d.target_id),
        operator_name: Set(d.operator_name),
        target_name: Set(d.target_name),
        action: Set(d.action.and_then(permission_action_name)),
        old_value: Set(audit_json_text(d.old_value)),
        new_value: Set(audit_json_text(d.new_value)),
        ip_address: Set(d.ip_address.unwrap_or_default()),
        request_id: Set(d.request_id.unwrap_or_default()),
        reason: Set(d.reason.unwrap_or_default()),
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
    PermissionAuditLogService,
    permission_audit_log_service_server,
    PermissionAuditLogService,
    sys_permission_audit_logs,
    PermissionAuditLog,
    ListPermissionAuditLogResponse,
    GetPermissionAuditLogRequest,
    get_permission_audit_log_request,
    permission_audit_proto,
    CreatePermissionAuditLogRequest,
    insert_permission_audit
);

#[cfg(test)]
mod tests {
    use super::*;

    /// The write side already stored the proto names; the read side
    /// parses them back — every declared member round-trips its own
    /// ordinal.
    #[test]
    fn the_action_column_round_trips_through_the_proto_names() {
        for v in [1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 100] {
            let name = permission_action_name(v).unwrap_or_else(|| panic!("action {v}"));
            assert_eq!(permission_action_num(Some(&name)), Some(v), "{name}");
        }
        assert_eq!(permission_action_name(1).as_deref(), Some("GRANT"));
        assert_eq!(permission_action_name(5).as_deref(), Some("CREATE"));
        assert_eq!(permission_action_name(9).as_deref(), Some("BULK_GRANT"));
        assert_eq!(permission_action_name(100).as_deref(), Some("OTHER"));
        // Unknown ordinals and foreign labels stay out of the table.
        for v in [0, -1, 15, 99, 101] {
            assert_eq!(permission_action_name(v), None, "{v}");
        }
        for junk in ["", "LOGIN", "grant", "1"] {
            assert_eq!(permission_action_num(Some(junk)), None, "{junk}");
        }
        assert_eq!(permission_action_num(None), None);
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use auditv1::get_permission_audit_log_request::QueryBy;
    use auditv1::permission_audit_log_service_server::PermissionAuditLogService as _;
    use auditv1::{
        CreatePermissionAuditLogRequest, GetPermissionAuditLogRequest, PermissionAuditLog,
    };
    use proto::proto::pagination::PagingRequest;
    use std::sync::Arc;

    fn pa_row(id: i64) -> store::entities::sys_permission_audit_logs::Model {
        store::entities::sys_permission_audit_logs::Model {
            id,
            created_at: None,
            tenant_id: Some(0),
            operator_id: Some(7),
            operator_name: Some("admin".into()),
            target_type: Some("role".into()),
            target_id: Some("3".into()),
            target_name: Some("editor".into()),
            action: Some("GRANT".into()),
            old_value: Some(serde_json::json!({"status": "OFF"})),
            new_value: None,
            ip_address: "127.0.0.1".into(),
            request_id: "req-1".into(),
            reason: "why".into(),
            log_hash: None,
            signature: None,
        }
    }

    #[test]
    fn audit_json_text_keeps_valid_json_and_strings_the_rest() {
        assert_eq!(audit_json_text(None), None);
        assert_eq!(
            audit_json_text(Some(r#"{"a":1}"#.into())),
            Some(serde_json::json!({"a": 1}))
        );
        assert_eq!(
            audit_json_text(Some("plain text".into())),
            Some(serde_json::Value::String("plain text".into()))
        );
        // Broken JSON lands as the verbatim string.
        assert_eq!(
            audit_json_text(Some("{nope".into())),
            Some(serde_json::Value::String("{nope".into()))
        );
    }

    #[test]
    fn permission_audit_proto_maps_the_row_back() {
        let got = permission_audit_proto(pa_row(1));
        assert_eq!(got.id, Some(1));
        assert_eq!(got.action, Some(1));
        assert_eq!(got.operator_id, Some(7));
        assert_eq!(got.operator_name.as_deref(), Some("admin"));
        assert_eq!(got.target_name.as_deref(), Some("editor"));
        // The JSON columns ride back as their text form.
        let old_text = got.old_value.clone().unwrap_or_default();
        assert_eq!(got.old_value.as_deref(), Some(old_text.as_str()));
        assert_eq!(old_text, r#"{"status":"OFF"}"#);
        assert_eq!(got.new_value, None);
        assert_eq!(got.ip_address.as_deref(), Some("127.0.0.1"));
        assert_eq!(got.reason.as_deref(), Some("why"));

        // A foreign varchar action reads as absent.
        let mut junk = pa_row(2);
        junk.action = Some("grant".into());
        assert_eq!(permission_audit_proto(junk).action, None);
    }

    #[tokio::test]
    async fn insert_permission_audit_stamps_and_writes_the_row() {
        let state = Script::new().q([pa_row(1)]).state();
        insert_permission_audit(
            &state.db,
            PermissionAuditLog {
                action: Some(5),
                old_value: Some("{}".into()),
                new_value: Some("not json".into()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 1);
        assert!(
            log[0].starts_with("INSERT INTO \"sys_permission_audit_logs\""),
            "{}",
            log[0]
        );
        // The write failing surfaces as Internal.
        let bare = state_bare();
        let err = insert_permission_audit(&bare.db, PermissionAuditLog::default())
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn list_maps_the_paged_rows_and_their_total() {
        let state = Script::new().q([count_row(1)]).q([pa_row(1)]).state();
        let svc = PermissionAuditLogService {
            state: Arc::clone(&state),
        };
        let resp = svc
            .list(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.total, 1);
        assert_eq!(resp.items[0].id, Some(1));
        assert_eq!(resp.items[0].target_type.as_deref(), Some("role"));
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[0].contains("COUNT(*)"), "{}", log[0]);
        // The page query failing answers Internal.
        let svc = PermissionAuditLogService {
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
            Request::new(GetPermissionAuditLogRequest {
                query_by: q,
                ..Default::default()
            })
        };
        let svc = PermissionAuditLogService {
            state: Script::new().q([pa_row(2)]).state(),
        };
        let got = svc
            .get(req(Some(QueryBy::Id(2))))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(2));

        let svc = PermissionAuditLogService {
            state: state_bare(),
        };
        let err = svc.get(req(None)).await.unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "query_by required")
        );
        let svc = PermissionAuditLogService {
            state: Script::new().none().state(),
        };
        let err = svc.get(req(Some(QueryBy::Id(9)))).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn create_requires_the_data_and_writes() {
        let svc = PermissionAuditLogService {
            state: state_bare(),
        };
        let err = svc
            .create(Request::new(CreatePermissionAuditLogRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "data required");

        let state = Script::new().q([pa_row(3)]).state();
        let svc = PermissionAuditLogService {
            state: Arc::clone(&state),
        };
        svc.create(Request::new(CreatePermissionAuditLogRequest {
            data: Some(PermissionAuditLog {
                target_type: Some("user".into()),
                ..Default::default()
            }),
        }))
        .await
        .unwrap();
        assert_eq!(sql_log(&state.db).len(), 1);
    }
}
