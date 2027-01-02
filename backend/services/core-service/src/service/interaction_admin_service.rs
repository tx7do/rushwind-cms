//! The interaction-admin service — the platform-admin purge/reset
//! face over the interaction ledgers and counters, with the audit
//! row per purge (the reference's interaction admin face).

use std::sync::Arc;

use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, TransactionTrait};
use tonic::{Request, Response, Status};

use crate::data::interaction_repo;
use crate::service::context::require_admin_operator;
use crate::service::interaction_service::metric_num;
use crate::service::interaction_service::InteractionService;
use crate::state::{bad, db_status, AppState};
use store::entities::{comment_likes, interaction_counters, post_likes, post_watches};

use interactionv1::interaction_service_server;
use proto::proto::audit::service::v1 as auditv1;
use proto::proto::interaction::service::v1 as interactionv1;

// ── Interaction admin (the清算 face) ─────────────────────────────────

/// The interaction_counters target_type column values (POST=1 /
/// COMMENT=2, the proto's enum numbers).
fn target_type_num(target_type: i32) -> Option<i16> {
    match target_type {
        1 => Some(1),
        2 => Some(2),
        _ => None,
    }
}

/// The admin清算 gate (the reference's requireAdminOperator): the
/// operator identity must ride the metadata (401 otherwise) and the
/// operator must sit in the platform/system context — tenant 0 in the
/// metadata bag (403 otherwise).
/// The purge/reset audit row (the reference's writeAudit: one
/// OperationAuditLog with the DELETE action; a failed audit write never
/// fails the RPC).
async fn write_purge_audit(
    db: &sea_orm::DatabaseConnection,
    operator_tenant_id: i64,
    operator_user_id: i64,
    resource_type: &str,
    resource_id: &str,
    success: bool,
) {
    let entry = auditv1::OperationAuditLog {
        tenant_id: Some(operator_tenant_id),
        user_id: Some(operator_user_id),
        resource_type: Some(resource_type.to_string()),
        resource_id: Some(resource_id.to_string()),
        action: Some(auditv1::operation_audit_log::ActionType::Delete as i32),
        success: Some(success),
        ..Default::default()
    };
    let _ = crate::service::operation_audit_log_service::insert_operation_audit(db, entry).await;
}

/// The target-wide ledger wipe + counter zero-out in one transaction
/// (the reference's PurgeTargetInteractions repo tail).
async fn purge_target_interactions_inner(
    db: &sea_orm::DatabaseConnection,
    target_type: i16,
    target_id: i64,
) -> Result<u32, Status> {
    let txn = db.begin().await.map_err(db_status)?;
    // The like ledgers follow the target family; the watches are
    // post-only but deleted unconditionally like the reference.
    let mut affected: u32 = match target_type {
        1 => interaction_repo::delete_post_likes_of_post(&txn, target_id).await?,
        _ => interaction_repo::delete_comment_likes_of_comment(&txn, target_id).await?,
    } as u32;
    affected += interaction_repo::delete_post_watches_of_post(&txn, target_id).await? as u32;
    // The counters zero out to row deletion: LIKE always, WATCH for
    // whatever row exists on this target.
    interaction_counters::Entity::delete_many()
        .filter(interaction_counters::Column::TargetType.eq(target_type))
        .filter(interaction_counters::Column::TargetId.eq(target_id))
        .filter(interaction_counters::Column::Metric.is_in([1i16, 2]))
        .exec(&txn)
        .await
        .map_err(db_status)?;
    txn.commit().await.map_err(db_status)?;
    Ok(affected)
}

/// The user-wide ledger wipe (the reference's PurgeUserInteractions):
/// every ledger row of the user goes and each removed row rolls its
/// target's counter back one step, all inside one transaction (the
/// reference splits it into 200-row short transactions; the port keeps
/// the single-transaction semantics).
async fn purge_user_interactions_inner(
    db: &sea_orm::DatabaseConnection,
    user_id: i64,
) -> Result<u32, Status> {
    let txn = db.begin().await.map_err(db_status)?;
    let mut affected: u32 = 0;
    // post likes (LIKE metric, target=post)
    for post_id in interaction_repo::post_like_targets_of_user(&txn, user_id).await? {
        interaction_repo::adjust_counter(&txn, 0, 1, post_id, 1, -1).await?;
        affected += 1;
    }
    post_likes::Entity::delete_many()
        .filter(post_likes::Column::UserId.eq(user_id))
        .exec(&txn)
        .await
        .map_err(db_status)?;
    // comment likes (LIKE metric, target=comment)
    for comment_id in interaction_repo::comment_like_targets_of_user(&txn, user_id).await? {
        interaction_repo::adjust_counter(&txn, 0, 2, comment_id, 1, -1).await?;
        affected += 1;
    }
    comment_likes::Entity::delete_many()
        .filter(comment_likes::Column::UserId.eq(user_id))
        .exec(&txn)
        .await
        .map_err(db_status)?;
    // post watches (WATCH metric, target=post)
    for post_id in interaction_repo::post_watch_targets_of_user(&txn, user_id).await? {
        interaction_repo::adjust_counter(&txn, 0, 1, post_id, 2, -1).await?;
        affected += 1;
    }
    post_watches::Entity::delete_many()
        .filter(post_watches::Column::UserId.eq(user_id))
        .exec(&txn)
        .await
        .map_err(db_status)?;
    txn.commit().await.map_err(db_status)?;
    Ok(affected)
}

/// The counter recompute (the reference's ResetCounter): count the
/// ledger truth for (target, metric), then push the counter row to it
/// inside one transaction.
async fn reset_counter_inner(
    db: &sea_orm::DatabaseConnection,
    target_type: i32,
    target_id: i64,
    metric: i32,
) -> Result<i64, Status> {
    // The ledger recount per metric family; WATCH counts the post
    // watches whatever the target type rides in on (like the reference).
    let recount: i64 = match (metric, target_type) {
        (1, 1) => interaction_repo::count_ledger(db, 1, 1, target_id).await? as i64,
        (1, 2) => interaction_repo::count_ledger(db, 1, 2, target_id).await? as i64,
        (1, _) => return Err(bad("invalid target type")),
        (2, _) => interaction_repo::count_ledger(db, 2, 1, target_id).await? as i64,
        _ => return Err(bad("invalid metric")),
    };
    let row_type = target_type_num(target_type).unwrap_or(1);
    let metric = metric_num(metric);
    let txn = db.begin().await.map_err(db_status)?;
    let delta = recount - interaction_repo::counter_of(&txn, row_type, target_id, metric).await?;
    if delta != 0 {
        interaction_repo::adjust_counter(&txn, 0, row_type, target_id, metric, delta).await?;
    }
    txn.commit().await.map_err(db_status)?;
    Ok(recount)
}

pub struct InteractionAdminService {
    pub state: Arc<AppState>,
}

#[async_trait::async_trait]
impl interactionv1::interaction_admin_service_server::InteractionAdminService
    for InteractionAdminService
{
    async fn purge_target_interactions(
        &self,
        request: Request<interactionv1::PurgeTargetInteractionsRequest>,
    ) -> Result<Response<interactionv1::PurgeTargetInteractionsResponse>, Status> {
        let (op_tid, op_uid) = require_admin_operator(&request)?;
        let req = request.into_inner();
        let target_type =
            target_type_num(req.target_type).ok_or_else(|| bad("invalid target type"))?;
        let target_id = req.target_id;

        let outcome = purge_target_interactions_inner(&self.state.db, target_type, target_id).await;
        write_purge_audit(
            &self.state.db,
            op_tid,
            op_uid,
            "interaction_counter",
            &target_id.to_string(),
            outcome.is_ok(),
        )
        .await;
        Ok(Response::new(
            interactionv1::PurgeTargetInteractionsResponse {
                affected_rows: outcome?,
            },
        ))
    }

    async fn purge_user_interactions(
        &self,
        request: Request<interactionv1::PurgeUserInteractionsRequest>,
    ) -> Result<Response<interactionv1::PurgeUserInteractionsResponse>, Status> {
        let (op_tid, op_uid) = require_admin_operator(&request)?;
        let req = request.into_inner();
        let user_id = req.user_id;

        let outcome = purge_user_interactions_inner(&self.state.db, user_id).await;
        write_purge_audit(
            &self.state.db,
            op_tid,
            op_uid,
            "interaction_user_ledger",
            &user_id.to_string(),
            outcome.is_ok(),
        )
        .await;
        Ok(Response::new(
            interactionv1::PurgeUserInteractionsResponse {
                affected_rows: outcome?,
            },
        ))
    }

    async fn reset_counter(
        &self,
        request: Request<interactionv1::ResetCounterRequest>,
    ) -> Result<Response<interactionv1::ResetCounterResponse>, Status> {
        let (op_tid, op_uid) = require_admin_operator(&request)?;
        let req = request.into_inner();
        let target_id = req.target_id;

        let outcome =
            reset_counter_inner(&self.state.db, req.target_type, target_id, req.metric).await;
        write_purge_audit(
            &self.state.db,
            op_tid,
            op_uid,
            "interaction_counter_reset",
            &target_id.to_string(),
            outcome.is_ok(),
        )
        .await;
        Ok(Response::new(interactionv1::ResetCounterResponse {
            recount: outcome?,
        }))
    }
}

impl InteractionAdminService {
    /// The admin counters read — shared with the public face.
    pub async fn get_counts(
        &self,
        request: Request<interactionv1::GetCountsRequest>,
    ) -> Result<Response<interactionv1::GetCountsResponse>, Status> {
        <InteractionService as interaction_service_server::InteractionService>::get_counts(
            &InteractionService {
                state: Arc::clone(&self.state),
            },
            request,
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{count_row, sql_log, state_bare, Script};
    use interactionv1::interaction_admin_service_server::InteractionAdminService as _;

    fn svc_of(state: &Arc<AppState>) -> InteractionAdminService {
        InteractionAdminService {
            state: Arc::clone(state),
        }
    }

    /// A request carrying the platform-operator identity.
    fn admin_request<T>(msg: T) -> Request<T> {
        let mut request = Request::new(msg);
        request
            .metadata_mut()
            .insert("x-user-id", "42".parse().unwrap());
        request
    }

    fn like_row(id: i64, post_id: i64) -> post_likes::Model {
        post_likes::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            tenant_id: Some(0),
            user_id: Some(2),
            post_id: Some(post_id),
        }
    }

    fn counter_row(
        id: i64,
        target_type: i16,
        metric: i16,
        count: i64,
    ) -> interaction_counters::Model {
        interaction_counters::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            tenant_id: Some(0),
            target_type: Some(target_type),
            target_id: Some(9),
            metric: Some(metric),
            count: Some(count),
        }
    }

    #[tokio::test]
    async fn the_faces_require_the_platform_operator() {
        // No identity: 401.
        let err = svc_of(&state_bare())
            .purge_target_interactions(Request::new(
                interactionv1::PurgeTargetInteractionsRequest::default(),
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unauthenticated);
        // A tenant operator: 403.
        let mut request = Request::new(interactionv1::PurgeTargetInteractionsRequest::default());
        request
            .metadata_mut()
            .insert("x-user-id", "42".parse().unwrap());
        request
            .metadata_mut()
            .insert("x-tenant-id", "7".parse().unwrap());
        let err = svc_of(&state_bare())
            .purge_target_interactions(request)
            .await
            .unwrap_err();
        assert_eq!(err.message(), "platform admin only");
        // An unknown target family is a bad request — before any statement.
        let err = svc_of(&state_bare())
            .purge_target_interactions(admin_request(
                interactionv1::PurgeTargetInteractionsRequest {
                    target_type: 3,
                    target_id: 9,
                },
            ))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "invalid target type");
    }

    #[tokio::test]
    async fn purge_target_wipes_the_ledgers_and_counters_in_one_txn() {
        // post family: the post's likes + watches + the LIKE/WATCH counters.
        let state = Script::new().exec(2).exec(1).exec(2).state();
        let svc = svc_of(&state);
        let resp = svc
            .purge_target_interactions(admin_request(
                interactionv1::PurgeTargetInteractionsRequest {
                    target_type: 1,
                    target_id: 9,
                },
            ))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.affected_rows, 3);
        let log = sql_log(&state.db);
        // BEGIN, the three wipes, COMMIT — and the best-effort audit row
        // (a failed audit write never fails the RPC: none was queued).
        assert_eq!(log[0], "BEGIN", "{}", log[0]);
        assert!(
            log[1].starts_with("DELETE FROM \"post_likes\""),
            "{}",
            log[1]
        );
        assert!(
            log[2].starts_with("DELETE FROM \"post_watches\""),
            "{}",
            log[2]
        );
        assert!(
            log[3].starts_with("DELETE FROM \"interaction_counters\""),
            "{}",
            log[3]
        );
        assert_eq!(log[4], "COMMIT", "{}", log[4]);

        // comment family: the comment's likes ride the comment branch.
        let state = Script::new().exec(4).exec(0).exec(0).state();
        let resp = svc_of(&state)
            .purge_target_interactions(admin_request(
                interactionv1::PurgeTargetInteractionsRequest {
                    target_type: 2,
                    target_id: 9,
                },
            ))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.affected_rows, 4);
        assert!(sql_log(&state.db)[1].starts_with("DELETE FROM \"comment_likes\""));

        // A failing wipe surfaces as Internal (the audit still best-efforts).
        let err = svc_of(&state_bare())
            .purge_target_interactions(admin_request(
                interactionv1::PurgeTargetInteractionsRequest {
                    target_type: 1,
                    target_id: 9,
                },
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn purge_user_rolls_the_counters_back_and_wipes() {
        // An empty ledger set wipes nothing: three scans, three wipes.
        let state = Script::new()
            .none()
            .exec(0)
            .none()
            .exec(0)
            .none()
            .exec(0)
            .state();
        let resp = svc_of(&state)
            .purge_user_interactions(admin_request(interactionv1::PurgeUserInteractionsRequest {
                user_id: 2,
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.affected_rows, 0);
        let log = sql_log(&state.db);
        assert_eq!(log[0], "BEGIN", "{}", log[0]);
        assert!(log[1].contains("\"post_likes\""), "{}", log[1]);
        assert!(
            log[2].starts_with("DELETE FROM \"post_likes\""),
            "{}",
            log[2]
        );
        assert!(log[3].contains("\"comment_likes\""), "{}", log[3]);
        assert!(
            log[4].starts_with("DELETE FROM \"comment_likes\""),
            "{}",
            log[4]
        );
        assert!(log[5].contains("\"post_watches\""), "{}", log[5]);
        assert!(
            log[6].starts_with("DELETE FROM \"post_watches\""),
            "{}",
            log[6]
        );
        assert_eq!(log[7], "COMMIT", "{}", log[7]);

        // One post like with drift: its counter rolls back to the ledger
        // truth before the wipe, and the row counts as affected.
        let state = Script::new()
            .q([like_row(1, 9)])
            .q([counter_row(2, 1, 1, 3)])
            .q([counter_row(2, 1, 1, 2)])
            .exec(0)
            .none()
            .exec(0)
            .none()
            .exec(0)
            .state();
        let resp = svc_of(&state)
            .purge_user_interactions(admin_request(interactionv1::PurgeUserInteractionsRequest {
                user_id: 2,
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.affected_rows, 1);
        let log = sql_log(&state.db);
        assert!(
            log[3].starts_with("UPDATE \"interaction_counters\""),
            "{}",
            log[3]
        );
    }

    #[tokio::test]
    async fn reset_counter_recounts_from_the_ledger() {
        // LIKE on a post counts post likes; the counter agrees → no write.
        let state = Script::new()
            .q([count_row(2)])
            .q([counter_row(1, 1, 1, 2)])
            .state();
        let resp = svc_of(&state)
            .reset_counter(admin_request(interactionv1::ResetCounterRequest {
                target_type: 1,
                target_id: 9,
                metric: 1,
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.recount, 2);
        // COUNT(*) before the txn, then BEGIN + counter read + COMMIT,
        // then the best-effort audit row.
        let log = sql_log(&state.db);
        assert_eq!(log.len(), 5, "{}", log.join(" | "));
        assert!(log[0].contains("COUNT(*)"), "{}", log[0]);
        assert_eq!(log[1], "BEGIN", "{}", log[1]);
        assert!(log[2].contains("\"interaction_counters\""), "{}", log[2]);
        assert_eq!(log[3], "COMMIT", "{}", log[3]);

        // Drift: the counter is pushed to the recount inside the txn.
        let state = Script::new()
            .q([count_row(5)])
            .q([counter_row(1, 1, 1, 2)])
            .q([counter_row(1, 1, 1, 2)])
            .q([counter_row(1, 1, 1, 5)])
            .state();
        let resp = svc_of(&state)
            .reset_counter(admin_request(interactionv1::ResetCounterRequest {
                target_type: 1,
                target_id: 9,
                metric: 1,
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.recount, 5);
        let log = sql_log(&state.db);
        assert!(
            log[4].starts_with("UPDATE \"interaction_counters\""),
            "{}",
            log[4]
        );

        // WATCH always recounts post watches; a missing counter row is
        // created at the recount.
        let state = Script::new()
            .q([count_row(3)])
            .none()
            .none()
            .q([counter_row(3, 1, 2, 3)])
            .state();
        let resp = svc_of(&state)
            .reset_counter(admin_request(interactionv1::ResetCounterRequest {
                target_type: 1,
                target_id: 9,
                metric: 2,
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.recount, 3);
        let log = sql_log(&state.db);
        assert!(
            log[4].starts_with("INSERT INTO \"interaction_counters\""),
            "{}",
            log[4]
        );

        // LIKE on a comment target counts comment likes.
        let state = Script::new()
            .q([count_row(1)])
            .q([counter_row(2, 2, 1, 1)])
            .state();
        let resp = svc_of(&state)
            .reset_counter(admin_request(interactionv1::ResetCounterRequest {
                target_type: 2,
                target_id: 9,
                metric: 1,
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.recount, 1);
        assert!(sql_log(&state.db)[0].contains("\"comment_likes\""));
    }

    #[tokio::test]
    async fn reset_counter_refuses_the_unknown_families_before_any_statement() {
        // LIKE on a page target: no ledger family.
        let err = svc_of(&state_bare())
            .reset_counter(admin_request(interactionv1::ResetCounterRequest {
                target_type: 3,
                target_id: 9,
                metric: 1,
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "invalid target type");
        // An undeclared metric.
        let err = svc_of(&state_bare())
            .reset_counter(admin_request(interactionv1::ResetCounterRequest {
                target_type: 1,
                target_id: 9,
                metric: 3,
            }))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "invalid metric");
        // No identity: 401 leads.
        let err = svc_of(&state_bare())
            .reset_counter(Request::new(interactionv1::ResetCounterRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unauthenticated);
    }

    #[tokio::test]
    async fn the_admin_get_counts_shares_the_public_face() {
        let svc = svc_of(&Script::new().q([counter_row(1, 1, 1, 3)]).state());
        let resp = svc
            .get_counts(Request::new(interactionv1::GetCountsRequest {
                target_ids: vec![9],
                metrics: vec![1],
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.counts[&9].counts[0].count, 3);
    }
}
