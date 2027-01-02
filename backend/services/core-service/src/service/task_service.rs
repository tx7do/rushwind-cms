//! The task service — admin CRUD over sys_tasks plus the
//! start/stop/restart controls as the enable-column flips (the
//! asynq registration/execution history is intentionally not
//! ported), mirroring the reference's task_service.go.

use std::sync::Arc;

use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, Set};
use tonic::{Request, Response, Status};

use crate::data::task_repo;
use crate::service::context::{optional_operator_user_id, tenant_of as request_tenant_of};
use crate::state::{bad, db_status, not_found, ts_to_proto, AppState};
use store::entities::sys_tasks;
use store::paging::fetch_paged;

use proto::proto::task::service::v1 as taskv1;

fn task_type_num(name: &str) -> Option<i32> {
    Some(match name {
        "PERIODIC" => 0,
        "DELAY" => 1,
        "WAIT_RESULT" => 2,
        _ => return None,
    })
}

fn task_type_name(v: i32) -> Option<&'static str> {
    Some(match v {
        0 => "PERIODIC",
        1 => "DELAY",
        2 => "WAIT_RESULT",
        _ => return None,
    })
}
// ── Task control ─────────────────────────────────────────────────────

pub struct TaskService {
    pub state: Arc<AppState>,
}

/// The reference's registered asynq task types — the two
/// RegisterSubscriber calls of asynq_server.go: pkg/task/backup.go's
/// "backup" and pkg/task/search_reindex.go's "search.reindex"
/// ("search.reindex.all" is declared but never subscribed, so it never
/// registers).
const REGISTERED_TASK_TYPES: [&str; 2] = ["backup", "search.reindex"];

fn task_proto(r: sys_tasks::Model) -> taskv1::Task {
    taskv1::Task {
        id: Some(r.id),
        r#type: r.r#type.as_deref().and_then(task_type_num),
        type_name: r.type_name,
        task_payload: r.task_payload.map(|v| v.to_string()),
        cron_spec: r.cron_spec,
        task_options: r.task_options.and_then(task_option_from_json),
        enable: r.enable,
        remark: r.remark,
        tenant_id: r.tenant_id,
        created_by: r.created_by,
        updated_by: r.updated_by,
        created_at: r.created_at.and_then(ts_to_proto),
        updated_at: r.updated_at.and_then(ts_to_proto),
        ..Default::default()
    }
}

/// The reference stores the payload string verbatim as the jsonb column
/// content; a non-JSON payload falls back to a JSON string so the insert
/// can't fail on the column cast.
fn task_payload_json(raw: &str) -> serde_json::Value {
    serde_json::from_str(raw).unwrap_or(serde_json::Value::String(raw.to_string()))
}

// TaskOption ↔ jsonb. The reference marshals the proto message through
// Go's encoding/json: camelCase json tags, {seconds,nanos} objects for
// the well-known duration/timestamp types, absent fields omitted. These
// converters mirror that shape on both directions.

fn duration_json(d: &pbjson_types::Duration) -> serde_json::Value {
    serde_json::json!({ "seconds": d.seconds, "nanos": d.nanos })
}

fn timestamp_json(t: &pbjson_types::Timestamp) -> serde_json::Value {
    serde_json::json!({ "seconds": t.seconds, "nanos": t.nanos })
}

fn duration_from_json(v: &serde_json::Value) -> Option<pbjson_types::Duration> {
    let m = v.as_object()?;
    Some(pbjson_types::Duration {
        seconds: m.get("seconds").and_then(|v| v.as_i64())?,
        nanos: m.get("nanos").and_then(|v| v.as_i64()).unwrap_or(0) as i32,
    })
}

fn timestamp_from_json(v: &serde_json::Value) -> Option<pbjson_types::Timestamp> {
    let m = v.as_object()?;
    Some(pbjson_types::Timestamp {
        seconds: m.get("seconds").and_then(|v| v.as_i64())?,
        nanos: m.get("nanos").and_then(|v| v.as_i64()).unwrap_or(0) as i32,
    })
}

fn task_option_to_json(o: &taskv1::TaskOption) -> serde_json::Value {
    let mut m = serde_json::Map::new();
    if let Some(v) = o.max_retry {
        m.insert("maxRetry".into(), serde_json::Value::from(v));
    }
    if let Some(d) = &o.timeout {
        m.insert("timeout".into(), duration_json(d));
    }
    if let Some(t) = &o.deadline {
        m.insert("deadline".into(), timestamp_json(t));
    }
    if let Some(d) = &o.process_in {
        m.insert("processIn".into(), duration_json(d));
    }
    if let Some(t) = &o.process_at {
        m.insert("processAt".into(), timestamp_json(t));
    }
    if let Some(d) = &o.unique_ttl {
        m.insert("uniqueTtl".into(), duration_json(d));
    }
    if let Some(d) = &o.retention {
        m.insert("retention".into(), duration_json(d));
    }
    if let Some(v) = &o.group {
        m.insert("group".into(), serde_json::Value::from(v.as_str()));
    }
    if let Some(v) = &o.task_id {
        m.insert("taskId".into(), serde_json::Value::from(v.as_str()));
    }
    serde_json::Value::Object(m)
}

fn task_option_from_json(v: serde_json::Value) -> Option<taskv1::TaskOption> {
    let m = v.as_object()?;
    Some(taskv1::TaskOption {
        max_retry: m.get("maxRetry").and_then(|v| v.as_u64()).map(|v| v as u32),
        timeout: m.get("timeout").and_then(duration_from_json),
        deadline: m.get("deadline").and_then(timestamp_from_json),
        process_in: m.get("processIn").and_then(duration_from_json),
        process_at: m.get("processAt").and_then(timestamp_from_json),
        unique_ttl: m.get("uniqueTtl").and_then(duration_from_json),
        retention: m.get("retention").and_then(duration_from_json),
        group: m.get("group").and_then(|v| v.as_str()).map(str::to_string),
        task_id: m.get("taskId").and_then(|v| v.as_str()).map(str::to_string),
    })
}

/// validateTaskFields — type_name is always required; a periodic task
/// also needs a cron_spec. An unset type reads as PERIODIC, like the
/// reference's proto3 getter (0).
fn validate_task_fields(t: &taskv1::Task) -> Result<(), Status> {
    if t.type_name.as_deref().unwrap_or("").is_empty() {
        return Err(bad("type_name is required"));
    }
    if t.r#type.unwrap_or(0) == taskv1::task::Type::Periodic as i32
        && t.cron_spec.as_deref().unwrap_or("").is_empty()
    {
        return Err(bad("cron_spec is required for periodic task"));
    }
    Ok(())
}

/// The Create row shape of the reference's taskRepo: nillable fields from
/// the submitted DTO, created_at always, an explicit id only when the
/// DTO carries one. `created_by` is passed separately (the
/// allow-missing update fallback swaps updated_by into it).
fn task_insert_model(
    data: taskv1::Task,
    created_by: Option<i64>,
    now: chrono::DateTime<chrono::FixedOffset>,
) -> sys_tasks::ActiveModel {
    let mut m = sys_tasks::ActiveModel {
        tenant_id: Set(data.tenant_id),
        r#type: Set(data.r#type.and_then(task_type_name).map(str::to_string)),
        type_name: Set(data.type_name),
        task_payload: Set(data.task_payload.as_deref().map(task_payload_json)),
        cron_spec: Set(data.cron_spec),
        task_options: Set(data.task_options.as_ref().map(task_option_to_json)),
        enable: Set(data.enable),
        remark: Set(data.remark),
        created_by: Set(created_by),
        created_at: Set(Some(now)),
        ..Default::default()
    };
    if let Some(id) = data.id {
        m.id = Set(id);
    }
    m
}

async fn set_all_tasks(db: &sea_orm::DatabaseConnection, enable: bool) -> Result<u64, Status> {
    use sea_orm::QueryFilter;
    let rows = sys_tasks::Entity::find()
        .filter(sys_tasks::Column::Enable.eq(!enable))
        .all(db)
        .await
        .map_err(db_status)?;
    let mut n = 0u64;
    for row in rows {
        let mut a: sys_tasks::ActiveModel = row.into();
        a.enable = Set(Some(enable));
        a.updated_at = Set(Some(store::now()));
        a.update(db).await.map_err(db_status)?;
        n += 1;
    }
    Ok(n)
}

#[async_trait::async_trait]
impl taskv1::task_service_server::TaskService for TaskService {
    async fn list(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<taskv1::ListTaskResponse>, Status> {
        let (rows, total) = fetch_paged(
            &self.state.db,
            sys_tasks::Entity::find(),
            &request.into_inner(),
        )
        .await
        .map_err(|e| Status::internal(e.message))?;
        Ok(Response::new(taskv1::ListTaskResponse {
            items: rows.into_iter().map(task_proto).collect(),
            total: total as i64,
        }))
    }

    async fn count(
        &self,
        _request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<taskv1::CountTaskResponse>, Status> {
        use sea_orm::PaginatorTrait as _;
        let total = sys_tasks::Entity::find()
            .count(&self.state.db)
            .await
            .map_err(db_status)?;
        Ok(Response::new(taskv1::CountTaskResponse {
            count: total as i64,
        }))
    }

    async fn get(
        &self,
        request: Request<taskv1::GetTaskRequest>,
    ) -> Result<Response<taskv1::Task>, Status> {
        // The type-name lookup is tenant-scoped: a named tenant sees its
        // own row, an authenticated platform caller sees the tenant-0
        // rows, an anonymous context is rejected (the reference's
        // Get-by-TypeName rule; the (tenant_id, type_name) pair is the
        // uniqueness key).
        let tenant_id = request_tenant_of(&request);
        let authed = request.metadata().get("x-user-id").is_some();
        let req = request.into_inner();
        let row = match req.query_by {
            Some(taskv1::get_task_request::QueryBy::Id(id)) => {
                task_repo::tasks_by_id(&self.state.db, id).await?
            }
            Some(taskv1::get_task_request::QueryBy::TypeName(type_name)) => {
                if !authed {
                    return Err(bad("tenant scope required to query task by type name"));
                }
                task_repo::task_by_type_name(&self.state.db, &type_name, tenant_id)
                    .await?
                    .ok_or_else(|| not_found("task"))?
            }
            None => return Err(bad("query_by required")),
        };
        Ok(Response::new(task_proto(row)))
    }

    async fn create(
        &self,
        request: Request<taskv1::CreateTaskRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("invalid parameter"));
        };
        validate_task_fields(&data)?;
        let created_by = data.created_by;
        task_repo::insert_tasks(
            &self.state.db,
            task_insert_model(data, created_by, store::now()),
        )
        .await?;
        // 偏差：参照仓随后 startTask 把任务注册进 asynq（失败仅记日志）。
        // 本移植没有调度执行体，enable 列即注册状态，调度执行属后续阶段。
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn update(
        &self,
        request: Request<taskv1::UpdateTaskRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let tenant_id = request_tenant_of(&request);
        let operator_id = optional_operator_user_id(&request);
        let req = request.into_inner();
        let Some(data) = req.data else {
            return Err(bad("invalid parameter"));
        };
        validate_task_fields(&data)?;
        let existing = sys_tasks::Entity::find_by_id(req.id)
            .one(&self.state.db)
            .await
            .map_err(db_status)?;
        if existing.is_none() {
            // allow_missing: the create fallback reuses the submitted
            // data with created_by taking updated_by's value (the
            // reference's swap).
            if req.allow_missing.unwrap_or(false) {
                let created_by = data.updated_by;
                task_repo::insert_tasks(
                    &self.state.db,
                    task_insert_model(data, created_by, store::now()),
                )
                .await?;
                return Ok(Response::new(pbjson_types::Empty {}));
            }
            // The reference updates through UpdateOneID, which errors on
            // a missing row.
            return Err(not_found("task"));
        }
        let row = existing.unwrap();
        // The reference's tenant predicate applies for named tenants
        // only; a cross-tenant UpdateOneID affects no rows → not found.
        if tenant_id > 0 && row.tenant_id.unwrap_or(0) != tenant_id {
            return Err(not_found("task"));
        }

        let mut a: sys_tasks::ActiveModel = row.into();
        if let Some(v) = data.r#type.and_then(task_type_name) {
            a.r#type = Set(Some(v.to_string()));
        }
        if let Some(v) = data.type_name {
            a.type_name = Set(Some(v));
        }
        if let Some(v) = data.task_payload.as_deref() {
            a.task_payload = Set(Some(task_payload_json(v)));
        }
        if let Some(v) = data.cron_spec {
            a.cron_spec = Set(Some(v));
        }
        if let Some(v) = data.enable {
            a.enable = Set(Some(v));
        }
        if let Some(v) = data.remark {
            a.remark = Set(Some(v));
        }
        if let Some(o) = data.task_options.as_ref() {
            a.task_options = Set(Some(task_option_to_json(o)));
        }
        a.updated_at = Set(Some(store::now()));
        // updated_by is forced from the caller identity, the client
        // value is ignored (the reference's viewer rule).
        if operator_id > 0 {
            a.updated_by = Set(Some(operator_id));
        }
        task_repo::update_tasks(&self.state.db, a).await?;
        // 偏差：参照仓更新后先移除旧的 asynq 注册项，再按新的 enable 状
        // 态重启。本移植没有调度执行体，enable 列即注册状态，调度执行属
        // 后续阶段。
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn delete(
        &self,
        request: Request<taskv1::DeleteTaskRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        let tenant_id = request_tenant_of(&request);
        let req = request.into_inner();
        let Some(taskv1::delete_task_request::QueryBy::Id(id)) = req.query_by else {
            return Err(bad("query_by required"));
        };
        // The reference gets the row first (a missing id 404s there),
        // then deletes, then stops the scheduler registration.
        task_repo::tasks_by_id(&self.state.db, id).await?;
        task_repo::delete_task_scoped(&self.state.db, id, (tenant_id > 0).then_some(tenant_id))
            .await?;
        // 偏差：参照仓随后 stopTask 移除 asynq 注册项；本移植无调度执行
        // 体，无需额外动作。
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn list_task_type_name(
        &self,
        _request: Request<pbjson_types::Empty>,
    ) -> Result<Response<taskv1::ListTaskTypeNameResponse>, Status> {
        // The reference reads the asynq scheduler's registered task
        // types; this port freezes the same set (see
        // REGISTERED_TASK_TYPES).
        Ok(Response::new(taskv1::ListTaskTypeNameResponse {
            type_names: REGISTERED_TASK_TYPES
                .iter()
                .map(|s| (*s).to_string())
                .collect(),
        }))
    }

    async fn start_all_task(
        &self,
        _request: Request<pbjson_types::Empty>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        set_all_tasks(&self.state.db, true).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn stop_all_task(
        &self,
        _request: Request<pbjson_types::Empty>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        set_all_tasks(&self.state.db, false).await?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn restart_all_task(
        &self,
        _request: Request<pbjson_types::Empty>,
    ) -> Result<Response<taskv1::RestartAllTaskResponse>, Status> {
        // Restart = stop then start (the enable flip both ways).
        set_all_tasks(&self.state.db, false).await?;
        let n = set_all_tasks(&self.state.db, true).await?;
        Ok(Response::new(taskv1::RestartAllTaskResponse {
            count: n as i32,
        }))
    }

    async fn control_task(
        &self,
        request: Request<taskv1::ControlTaskRequest>,
    ) -> Result<Response<pbjson_types::Empty>, Status> {
        // The lookup follows the reference's Get-by-TypeName tenant
        // scoping; the enable flip stands in for the scheduler
        // registration (the execution body is a later phase).
        let tenant_id = request_tenant_of(&request);
        let authed = request.metadata().get("x-user-id").is_some();
        let req = request.into_inner();
        if !authed {
            return Err(bad("tenant scope required to query task by type name"));
        }
        let row = task_repo::task_by_type_name(&self.state.db, &req.type_name, tenant_id)
            .await?
            .ok_or_else(|| not_found("task"))?;
        let mut a: sys_tasks::ActiveModel = row.into();
        a.updated_at = Set(Some(store::now()));
        // The control switch follows the reference's ControlTask:
        // Start=0, Stop=1, Restart=2 (restart = stop then start, so the
        // end state is enabled). The reference's startTask/stopTask also
        // error on an already-disabled task — an asynq registration
        // guard this port doesn't reproduce.
        match taskv1::control_task_request::ControlType::try_from(req.control_type) {
            Ok(taskv1::control_task_request::ControlType::Start) => a.enable = Set(Some(true)),
            Ok(taskv1::control_task_request::ControlType::Stop) => a.enable = Set(Some(false)),
            Ok(taskv1::control_task_request::ControlType::Restart) => a.enable = Set(Some(true)),
            Err(_) => {
                let value = req.control_type;
                return Err(bad(&format!("unknown control type: {value}")));
            }
        }
        a.update(&self.state.db).await.map_err(db_status)?;
        Ok(Response::new(pbjson_types::Empty {}))
    }

    async fn list_task_executions(
        &self,
        _request: Request<taskv1::ListTaskExecutionsRequest>,
    ) -> Result<Response<taskv1::ListTaskExecutionsResponse>, Status> {
        // 偏差：参照仓经 asynq Inspector 聚合 default 队列的四态执行实
        // 例（completed/archived/active/pending）。本移植没有执行历史存
        // 储（调度执行属后续阶段），返回空列表。
        Ok(Response::new(taskv1::ListTaskExecutionsResponse {
            items: Vec::new(),
            total: 0,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_type_round_trips_and_rejects_unknowns() {
        for (name, num) in [("PERIODIC", 0), ("DELAY", 1), ("WAIT_RESULT", 2)] {
            assert_eq!(task_type_num(name), Some(num), "{name}");
            assert_eq!(task_type_name(num), Some(name), "{num}");
        }
        for num in [3, -1, 100] {
            assert_eq!(task_type_name(num), None, "{num}");
        }
        for name in ["CRON", "periodic", ""] {
            assert_eq!(task_type_num(name), None, "{name}");
        }
    }

    // ── the JSON bridges ─────────────────────────────────────────────

    #[test]
    fn task_option_round_trips_through_the_golden_json() {
        let duration = |seconds: i64, nanos: i32| pbjson_types::Duration { seconds, nanos };
        let stamp = |seconds: i64, nanos: i32| pbjson_types::Timestamp { seconds, nanos };
        let option = taskv1::TaskOption {
            max_retry: Some(3),
            timeout: Some(duration(30, 500_000_000)),
            deadline: Some(stamp(1_700_000_000, 1)),
            process_in: Some(duration(5, 0)),
            process_at: Some(stamp(1_700_000_360, 0)),
            unique_ttl: Some(duration(60, 0)),
            retention: Some(duration(3_600, 0)),
            group: Some("backup".into()),
            task_id: Some("job-1".into()),
        };
        assert_eq!(
            task_option_to_json(&option),
            serde_json::json!({
                "maxRetry": 3,
                "timeout": {"seconds": 30, "nanos": 500000000},
                "deadline": {"seconds": 1700000000, "nanos": 1},
                "processIn": {"seconds": 5, "nanos": 0},
                "processAt": {"seconds": 1700000360, "nanos": 0},
                "uniqueTtl": {"seconds": 60, "nanos": 0},
                "retention": {"seconds": 3600, "nanos": 0},
                "group": "backup",
                "taskId": "job-1"
            })
        );
        assert_eq!(
            task_option_from_json(task_option_to_json(&option)),
            Some(option)
        );
    }

    #[test]
    fn task_option_omits_absent_members_and_drops_malformed_ones() {
        assert_eq!(
            task_option_to_json(&taskv1::TaskOption::default()),
            serde_json::json!({})
        );
        // A non-object column is not an option.
        for stored in [
            serde_json::json!("x"),
            serde_json::json!(null),
            serde_json::json!([]),
        ] {
            assert!(task_option_from_json(stored.clone()).is_none(), "{stored}");
        }
        // A nested value without `seconds` drops out whole; `nanos`
        // defaults to 0.
        let back = task_option_from_json(serde_json::json!({
            "timeout": {"nanos": 5},
            "deadline": {"seconds": 7},
            "maxRetry": -1,
            "group": 7
        }))
        .unwrap();
        assert_eq!(back.timeout, None);
        assert_eq!(
            back.deadline,
            Some(pbjson_types::Timestamp {
                seconds: 7,
                nanos: 0
            })
        );
        assert_eq!(back.max_retry, None);
        assert_eq!(back.group, None);
        // An unknown key is ignored rather than failing the whole option.
        let back =
            task_option_from_json(serde_json::json!({"maxRetry": 4, "unknown": true})).unwrap();
        assert_eq!(back.max_retry, Some(4));
    }

    #[test]
    fn task_payload_keeps_non_json_text_verbatim() {
        assert_eq!(task_payload_json(r#"{"a":1}"#), serde_json::json!({"a": 1}));
        assert_eq!(task_payload_json("plain"), serde_json::json!("plain"));
        assert_eq!(task_payload_json(""), serde_json::json!(""));
        assert_eq!(task_payload_json("{nope"), serde_json::json!("{nope"));
    }

    // ── validation ───────────────────────────────────────────────────

    #[test]
    fn validation_requires_a_type_name_and_a_cron_for_periodic_tasks() {
        let periodic = taskv1::task::Type::Periodic as i32;
        let task = |r#type: Option<i32>, type_name: &str, cron_spec: &str| taskv1::Task {
            r#type,
            type_name: Some(type_name.into()),
            cron_spec: Some(cron_spec.into()),
            ..Default::default()
        };
        assert!(validate_task_fields(&task(Some(periodic), "backup", "0 0 * * *")).is_ok());
        // A delay task needs no cron.
        let delay = taskv1::task::Type::Delay as i32;
        assert!(validate_task_fields(&task(Some(delay), "cleanup", "")).is_ok());
        // A periodic task without a cron is refused ...
        let err = validate_task_fields(&task(Some(periodic), "backup", "")).unwrap_err();
        assert_eq!(err.code(), tonic::Code::InvalidArgument);
        assert_eq!(err.message(), "cron_spec is required for periodic task");
        // ... and an absent type reads as PERIODIC (the zero ordinal), so
        // it needs one too.
        assert!(validate_task_fields(&task(None, "backup", "")).is_err());
        assert!(validate_task_fields(&task(None, "backup", "0 0 * * *")).is_ok());
        // The type name is required for every type, and the check leads.
        let wait_result = taskv1::task::Type::WaitResult as i32;
        let err = validate_task_fields(&task(Some(wait_result), "", "")).unwrap_err();
        assert_eq!(err.message(), "type_name is required");
        let err = validate_task_fields(&task(Some(periodic), "", "")).unwrap_err();
        assert_eq!(err.message(), "type_name is required");
        let err = validate_task_fields(&taskv1::Task::default()).unwrap_err();
        assert_eq!(
            (err.code(), err.message()),
            (tonic::Code::InvalidArgument, "type_name is required")
        );
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, state_bare, Script};
    use proto::proto::pagination::PagingRequest;
    use proto::proto::task::service::v1::task_service_server::TaskService as _;
    use proto::proto::task::service::v1::{
        ControlTaskRequest, CreateTaskRequest, DeleteTaskRequest, GetTaskRequest,
        ListTaskExecutionsRequest, Task, UpdateTaskRequest,
    };
    use std::sync::Arc;

    fn trow(id: i64, enable: bool, tenant: i64) -> sys_tasks::Model {
        sys_tasks::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            created_by: None,
            updated_by: None,
            deleted_by: None,
            remark: None,
            tenant_id: Some(tenant),
            r#type: Some("PERIODIC".into()),
            type_name: Some("backup".into()),
            task_payload: None,
            cron_spec: Some("0 0 * * *".into()),
            task_options: None,
            enable: Some(enable),
        }
    }

    fn task_data() -> Option<Task> {
        Some(Task {
            r#type: Some(taskv1::task::Type::Periodic as i32),
            type_name: Some("backup".into()),
            cron_spec: Some("0 0 * * *".into()),
            enable: Some(true),
            ..Default::default()
        })
    }

    /// A request carrying the operator identity.
    fn authed<T>(msg: T) -> Request<T> {
        let mut r = Request::new(msg);
        r.metadata_mut().insert("x-user-id", "7".parse().unwrap());
        r
    }

    #[tokio::test]
    async fn list_maps_the_paged_rows_and_their_total() {
        let state = Script::new()
            .q([count_row(1)])
            .q([trow(1, true, 0)])
            .state();
        let svc = TaskService {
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
        assert_eq!(item.r#type, Some(0));
        assert_eq!(item.type_name.as_deref(), Some("backup"));
        assert!(item.enable.unwrap());
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[0].contains("COUNT(*)"), "{}", log[0]);
        // The page query failing answers Internal.
        let svc = TaskService {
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
        let svc = TaskService {
            state: Script::new().q([count_row(2)]).state(),
        };
        let resp = svc
            .count(Request::new(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.count, 2);
        let svc = TaskService {
            state: Script::new().q_err(db_err()).state(),
        };
        let err = svc
            .count(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn get_resolves_by_id_or_scoped_type_name() {
        let req = |q: Option<taskv1::get_task_request::QueryBy>| {
            Request::new(GetTaskRequest {
                query_by: q,
                ..Default::default()
            })
        };
        // By id needs no identity.
        let svc = TaskService {
            state: Script::new().q([trow(1, true, 0)]).state(),
        };
        let got = svc
            .get(req(Some(taskv1::get_task_request::QueryBy::Id(1))))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(1));

        // By type name without an identity: refused before any query.
        let svc = TaskService {
            state: state_bare(),
        };
        let err = svc
            .get(req(Some(taskv1::get_task_request::QueryBy::TypeName(
                "backup".into(),
            ))))
            .await
            .unwrap_err();
        assert_eq!(
            err.message(),
            "tenant scope required to query task by type name"
        );

        // With an identity: the scoped lookup rides type_name.
        let state = Script::new().q([trow(2, true, 0)]).state();
        let svc = TaskService {
            state: Arc::clone(&state),
        };
        let got = svc
            .get(authed(GetTaskRequest {
                query_by: Some(taskv1::get_task_request::QueryBy::TypeName("backup".into())),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(got.id, Some(2));
        let log = sql_log(&state.db);
        assert!(log[0].contains("\"type_name\""), "{}", log[0]);

        // A scoped miss is not found; no discriminator is refused.
        let svc = TaskService {
            state: Script::new().none().state(),
        };
        let err = svc
            .get(authed(GetTaskRequest {
                query_by: Some(taskv1::get_task_request::QueryBy::TypeName("backup".into())),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
        let svc = TaskService {
            state: state_bare(),
        };
        let err = svc.get(req(None)).await.unwrap_err();
        assert_eq!(err.message(), "query_by required");
    }

    #[tokio::test]
    async fn create_validates_then_inserts() {
        let svc = TaskService {
            state: state_bare(),
        };
        let err = svc
            .create(Request::new(CreateTaskRequest { data: None }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "invalid parameter");
        let err = svc
            .create(Request::new(CreateTaskRequest {
                data: Some(Task {
                    type_name: None,
                    ..Default::default()
                }),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "type_name is required");
        let err = svc
            .create(Request::new(CreateTaskRequest {
                data: Some(Task {
                    r#type: Some(taskv1::task::Type::Periodic as i32),
                    type_name: Some("backup".into()),
                    ..Default::default()
                }),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "cron_spec is required for periodic task");

        // The happy path inserts through RETURNING.
        let state = Script::new().q([trow(9, true, 0)]).state();
        let svc = TaskService {
            state: Arc::clone(&state),
        };
        svc.create(Request::new(CreateTaskRequest { data: task_data() }))
            .await
            .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 1);
        assert!(
            log[0].starts_with("INSERT INTO \"sys_tasks\""),
            "{}",
            log[0]
        );
        // A failing insert surfaces as Internal.
        let svc = TaskService {
            state: state_bare(),
        };
        let err = svc
            .create(Request::new(CreateTaskRequest { data: task_data() }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn update_follows_allow_missing_and_the_tenant_scope() {
        let svc = TaskService {
            state: state_bare(),
        };
        let err = svc
            .update(Request::new(UpdateTaskRequest {
                id: 1,
                data: None,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "invalid parameter");
        let err = svc
            .update(Request::new(UpdateTaskRequest {
                id: 1,
                data: Some(Task::default()),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "type_name is required");

        // Missing with allow_missing: the create fallback (created_by
        // takes updated_by's value).
        let state = Script::new().none().q([trow(12, true, 0)]).state();
        let svc = TaskService {
            state: Arc::clone(&state),
        };
        svc.update(Request::new(UpdateTaskRequest {
            id: 12,
            allow_missing: Some(true),
            data: Some(Task {
                type_name: Some("search.reindex".into()),
                cron_spec: Some("0 * * * *".into()),
                updated_by: Some(7),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(
            log[1].starts_with("INSERT INTO \"sys_tasks\""),
            "{}",
            log[1]
        );

        // Missing without the switch: not found.
        let svc = TaskService {
            state: Script::new().none().state(),
        };
        let err = svc
            .update(Request::new(UpdateTaskRequest {
                id: 1,
                data: task_data(),
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);

        // A named tenant cannot touch another tenant's row.
        let mut request = authed(UpdateTaskRequest {
            id: 1,
            data: task_data(),
            ..Default::default()
        });
        request
            .metadata_mut()
            .insert("x-tenant-id", "5".parse().unwrap());
        let svc = TaskService {
            state: Script::new().q([trow(1, true, 9)]).state(),
        };
        let err = svc.update(request).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);

        // The happy path patches and forces the operator stamp.
        let state = Script::new()
            .q([trow(1, true, 0)])
            .q([trow(1, false, 0)])
            .state();
        let svc = TaskService {
            state: Arc::clone(&state),
        };
        svc.update(authed(UpdateTaskRequest {
            id: 1,
            data: Some(Task {
                type_name: Some("backup".into()),
                cron_spec: Some("0 * * * *".into()),
                enable: Some(false),
                remark: Some("paused".into()),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[1].starts_with("UPDATE \"sys_tasks\""), "{}", log[1]);
        assert!(log[1].contains("\"enable\""), "{}", log[1]);
    }

    #[tokio::test]
    async fn delete_requires_the_id_discriminator() {
        let svc = TaskService {
            state: state_bare(),
        };
        let err = svc
            .delete(Request::new(DeleteTaskRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "query_by required");

        // The reference reads the row first, then deletes.
        let state = Script::new().q([trow(1, true, 0)]).exec(1).state();
        let svc = TaskService {
            state: Arc::clone(&state),
        };
        svc.delete(Request::new(DeleteTaskRequest {
            query_by: Some(taskv1::delete_task_request::QueryBy::Id(1)),
        }))
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(
            log[1].starts_with("DELETE FROM \"sys_tasks\""),
            "{}",
            log[1]
        );

        // The leading read failing surfaces as Internal.
        let svc = TaskService {
            state: state_bare(),
        };
        let err = svc
            .delete(Request::new(DeleteTaskRequest {
                query_by: Some(taskv1::delete_task_request::QueryBy::Id(1)),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn the_type_name_list_is_the_frozen_registration_set() {
        let svc = TaskService {
            state: state_bare(),
        };
        let resp = svc
            .list_task_type_name(Request::new(pbjson_types::Empty {}))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.type_names, ["backup", "search.reindex"]);
    }

    #[tokio::test]
    async fn start_stop_and_restart_flip_the_enable_column() {
        // Start: fetch the disabled rows, then write each back enabled.
        let state = Script::new()
            .q([trow(1, false, 0), trow(2, false, 0)])
            .q([trow(1, true, 0)])
            .q([trow(2, true, 0)])
            .state();
        let svc = TaskService {
            state: Arc::clone(&state),
        };
        svc.start_all_task(Request::new(pbjson_types::Empty {}))
            .await
            .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 3);
        assert!(log[1].starts_with("UPDATE \"sys_tasks\""), "{}", log[1]);

        // Stop: fetch the enabled rows.
        let state = Script::new()
            .q([trow(1, true, 0)])
            .q([trow(1, false, 0)])
            .state();
        let svc = TaskService {
            state: Arc::clone(&state),
        };
        svc.stop_all_task(Request::new(pbjson_types::Empty {}))
            .await
            .unwrap();
        assert_eq!(sql_log(&state.db).len(), 2);

        // Restart = stop then start; the count reports the started rows.
        let state = Script::new()
            .q([trow(1, true, 0)])
            .q([trow(1, false, 0)])
            .q([trow(1, false, 0)])
            .q([trow(1, true, 0)])
            .state();
        let svc = TaskService {
            state: Arc::clone(&state),
        };
        let resp = svc
            .restart_all_task(Request::new(pbjson_types::Empty {}))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.count, 1);

        // The fetch failing surfaces as Internal.
        let svc = TaskService {
            state: state_bare(),
        };
        let err = svc
            .start_all_task(Request::new(pbjson_types::Empty {}))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn control_task_flips_enable_by_the_control_type() {
        // No identity: refused before the lookup.
        let svc = TaskService {
            state: state_bare(),
        };
        let err = svc
            .control_task(Request::new(ControlTaskRequest {
                control_type: taskv1::control_task_request::ControlType::Start as i32,
                type_name: "backup".into(),
            }))
            .await
            .unwrap_err();
        assert_eq!(
            err.message(),
            "tenant scope required to query task by type name"
        );

        // An unknown control type is refused after the lookup.
        let svc = TaskService {
            state: Script::new().q([trow(1, true, 0)]).state(),
        };
        let err = svc
            .control_task(authed(ControlTaskRequest {
                control_type: 99,
                type_name: "backup".into(),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "unknown control type: 99");

        // Start enables; the write rides RETURNING.
        let state = Script::new()
            .q([trow(1, false, 0)])
            .q([trow(1, true, 0)])
            .state();
        let svc = TaskService {
            state: Arc::clone(&state),
        };
        svc.control_task(authed(ControlTaskRequest {
            control_type: taskv1::control_task_request::ControlType::Start as i32,
            type_name: "backup".into(),
        }))
        .await
        .unwrap();
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 2);
        assert!(log[1].starts_with("UPDATE \"sys_tasks\""), "{}", log[1]);

        // Stop disables; a scoped miss is not found.
        let state = Script::new()
            .q([trow(1, true, 0)])
            .q([trow(1, false, 0)])
            .state();
        let svc = TaskService {
            state: Arc::clone(&state),
        };
        svc.control_task(authed(ControlTaskRequest {
            control_type: taskv1::control_task_request::ControlType::Stop as i32,
            type_name: "backup".into(),
        }))
        .await
        .unwrap();
        let svc = TaskService {
            state: Script::new().none().state(),
        };
        let err = svc
            .control_task(authed(ControlTaskRequest {
                control_type: taskv1::control_task_request::ControlType::Restart as i32,
                type_name: "backup".into(),
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn task_executions_answer_the_empty_history() {
        let svc = TaskService {
            state: state_bare(),
        };
        let resp = svc
            .list_task_executions(Request::new(ListTaskExecutionsRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert!(resp.items.is_empty());
        assert_eq!(resp.total, 0);
    }
}
