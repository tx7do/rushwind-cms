//! The interaction service — likes/watches over the interaction
//! counter table (the ledger writes), mirroring the reference's
//! interaction_service.go.

use std::sync::Arc;

use sea_orm::{ActiveModelTrait, ColumnTrait, EntityTrait, QueryFilter, Set};
use tonic::{Request, Response, Status};

use crate::data::post_repo;
use crate::service::context::operator_of;
use crate::state::{bad, db_status, AppState};
use store::entities::{comment_likes, interaction_counters, post_likes, post_watches};
use store::paging::fetch_paged;

use proto::proto::content::service::v1 as contentv1;
use proto::proto::interaction::service::v1 as interactionv1;

// ── Interaction ──────────────────────────────────────────────────────

/// The metric column value of a counter row — the proto CounterMetric
/// ordinal verbatim (LIKE=1 / WATCH=2 / VIEW=3), the reference's
/// `uint8(metric)` pass-through over the numeric column.
pub(crate) fn metric_num(metric: i32) -> i16 {
    metric as i16
}

#[allow(dead_code)] // the like/unlike/watch write paths land with the interaction phase
async fn bump_counter(
    db: &sea_orm::DatabaseConnection,
    tenant_id: i64,
    _target_type: &str,
    target_id: i64,
    metric: i16,
    delta: i64,
) -> Result<i64, Status> {
    let row = interaction_counters::Entity::find()
        .filter(
            sea_orm::Condition::all()
                .add(interaction_counters::Column::TargetType.eq(1))
                .add(interaction_counters::Column::TargetId.eq(target_id))
                .add(interaction_counters::Column::Metric.eq(metric)),
        )
        .one(db)
        .await
        .map_err(db_status)?;
    match row {
        Some(row) => {
            let next = (row.count.unwrap_or(0) + delta).max(0);
            let mut a: interaction_counters::ActiveModel = row.into();
            a.count = Set(Some(next));
            a.update(db).await.map_err(db_status)?;
            Ok(next)
        }
        None => {
            if delta <= 0 {
                return Ok(0);
            }
            interaction_counters::ActiveModel {
                tenant_id: Set(Some(tenant_id)),
                target_type: Set(Some(1)),
                target_id: Set(Some(target_id)),
                metric: Set(Some(metric)),
                count: Set(Some(delta)),
                created_at: Set(Some(store::now())),
                ..Default::default()
            }
            .insert(db)
            .await
            .map_err(db_status)?;
            Ok(delta)
        }
    }
}

async fn read_counter(
    db: &sea_orm::DatabaseConnection,
    _target_type: &str,
    target_id: i64,
    metric: i16,
) -> i64 {
    interaction_counters::Entity::find()
        .filter(
            sea_orm::Condition::all()
                .add(interaction_counters::Column::TargetType.eq(1))
                .add(interaction_counters::Column::TargetId.eq(target_id))
                .add(interaction_counters::Column::Metric.eq(metric)),
        )
        .one(db)
        .await
        .ok()
        .flatten()
        .and_then(|r| r.count)
        .unwrap_or(0)
}

pub struct InteractionService {
    pub state: Arc<AppState>,
}

/// Like a post (the C-side user ledger row + counter bump, idempotent).
async fn like_post(
    db: &sea_orm::DatabaseConnection,
    user_id: i64,
    post_id: i64,
    on: bool,
) -> Result<bool, Status> {
    use sea_orm::ActiveModelTrait;
    use store::entities::post_likes;
    let existing = post_likes::Entity::find()
        .filter(
            sea_orm::Condition::all()
                .add(post_likes::Column::UserId.eq(user_id))
                .add(post_likes::Column::PostId.eq(post_id)),
        )
        .one(db)
        .await
        .map_err(db_status)?;
    let changed = match (&existing, on) {
        (None, true) => {
            post_likes::ActiveModel {
                user_id: Set(Some(user_id)),
                post_id: Set(Some(post_id)),
                tenant_id: Set(Some(0)),
                created_at: Set(Some(store::now())),
                ..Default::default()
            }
            .insert(db)
            .await
            .map_err(db_status)?;
            true
        }
        (Some(row), false) => {
            post_likes::Entity::delete_by_id(row.id)
                .exec(db)
                .await
                .map_err(db_status)?;
            true
        }
        _ => false,
    };
    if changed {
        bump_counter(db, 0, "", post_id, 1, if on { 1 } else { -1 }).await?;
    }
    Ok(on)
}

/// Watch/unwatch mirrors the like ledger.
async fn watch_post(
    db: &sea_orm::DatabaseConnection,
    user_id: i64,
    post_id: i64,
    on: bool,
) -> Result<bool, Status> {
    use sea_orm::ActiveModelTrait;
    use store::entities::post_watches;
    let existing = post_watches::Entity::find()
        .filter(
            sea_orm::Condition::all()
                .add(post_watches::Column::UserId.eq(user_id))
                .add(post_watches::Column::PostId.eq(post_id)),
        )
        .one(db)
        .await
        .map_err(db_status)?;
    let changed = match (&existing, on) {
        (None, true) => {
            post_watches::ActiveModel {
                user_id: Set(Some(user_id)),
                post_id: Set(Some(post_id)),
                tenant_id: Set(Some(0)),
                created_at: Set(Some(store::now())),
                ..Default::default()
            }
            .insert(db)
            .await
            .map_err(db_status)?;
            true
        }
        (Some(row), false) => {
            post_watches::Entity::delete_by_id(row.id)
                .exec(db)
                .await
                .map_err(db_status)?;
            true
        }
        _ => false,
    };
    if changed {
        bump_counter(db, 0, "", post_id, 2, if on { 1 } else { -1 }).await?;
    }
    Ok(on)
}

#[async_trait::async_trait]
impl interactionv1::interaction_service_server::InteractionService for InteractionService {
    async fn like(
        &self,
        request: Request<interactionv1::LikeRequest>,
    ) -> Result<Response<interactionv1::LikeResponse>, Status> {
        let user_id = operator_of(&request)?;
        let req = request.into_inner();
        let liked = like_post(&self.state.db, user_id, req.target_id, true).await?;
        let count = read_counter(&self.state.db, "", req.target_id, 1).await;
        Ok(Response::new(interactionv1::LikeResponse {
            liked,
            like_count: count as i32,
        }))
    }

    async fn unlike(
        &self,
        request: Request<interactionv1::LikeRequest>,
    ) -> Result<Response<interactionv1::LikeResponse>, Status> {
        let user_id = operator_of(&request)?;
        let req = request.into_inner();
        let liked = like_post(&self.state.db, user_id, req.target_id, false).await?;
        let count = read_counter(&self.state.db, "", req.target_id, 1).await;
        Ok(Response::new(interactionv1::LikeResponse {
            liked,
            like_count: count as i32,
        }))
    }

    async fn watch(
        &self,
        request: Request<interactionv1::WatchRequest>,
    ) -> Result<Response<interactionv1::WatchResponse>, Status> {
        let user_id = operator_of(&request)?;
        let req = request.into_inner();
        let watched = watch_post(&self.state.db, user_id, req.post_id, true).await?;
        let count = read_counter(&self.state.db, "", req.post_id, 2).await;
        Ok(Response::new(interactionv1::WatchResponse {
            watched,
            watch_count: count as i32,
        }))
    }

    async fn unwatch(
        &self,
        request: Request<interactionv1::WatchRequest>,
    ) -> Result<Response<interactionv1::WatchResponse>, Status> {
        let user_id = operator_of(&request)?;
        let req = request.into_inner();
        let watched = watch_post(&self.state.db, user_id, req.post_id, false).await?;
        let count = read_counter(&self.state.db, "", req.post_id, 2).await;
        Ok(Response::new(interactionv1::WatchResponse {
            watched,
            watch_count: count as i32,
        }))
    }

    async fn get_interaction_status(
        &self,
        request: Request<interactionv1::GetInteractionStatusRequest>,
    ) -> Result<Response<interactionv1::GetInteractionStatusResponse>, Status> {
        let user_id = operator_of(&request)?;
        let req = request.into_inner();
        // Every requested id answers (liked=false/watched=false unless a
        // ledger row says otherwise).
        let mut statuses: std::collections::HashMap<u32, interactionv1::InteractionStatus> = req
            .target_ids
            .iter()
            .map(|&id| {
                (
                    id as u32,
                    interactionv1::InteractionStatus {
                        liked: false,
                        watched: false,
                    },
                )
            })
            .collect();
        let ids: Vec<i64> = req.target_ids.clone();
        match req.target_type {
            1 => {
                // post: liked off post_likes, watched off post_watches
                let liked = post_likes::Entity::find()
                    .filter(post_likes::Column::UserId.eq(user_id))
                    .filter(post_likes::Column::PostId.is_in(ids.clone()))
                    .all(&self.state.db)
                    .await
                    .map_err(db_status)?;
                for row in liked {
                    if let Some(pid) = row.post_id {
                        if let Some(status) = statuses.get_mut(&(pid as u32)) {
                            status.liked = true;
                        }
                    }
                }
                let watched = post_watches::Entity::find()
                    .filter(post_watches::Column::UserId.eq(user_id))
                    .filter(post_watches::Column::PostId.is_in(ids))
                    .all(&self.state.db)
                    .await
                    .map_err(db_status)?;
                for row in watched {
                    if let Some(pid) = row.post_id {
                        if let Some(status) = statuses.get_mut(&(pid as u32)) {
                            status.watched = true;
                        }
                    }
                }
            }
            2 => {
                // comment: liked off comment_likes; watching is post-only
                // so watched keeps its false init
                let liked = comment_likes::Entity::find()
                    .filter(comment_likes::Column::UserId.eq(user_id))
                    .filter(comment_likes::Column::CommentId.is_in(ids))
                    .all(&self.state.db)
                    .await
                    .map_err(db_status)?;
                for row in liked {
                    if let Some(cid) = row.comment_id {
                        if let Some(status) = statuses.get_mut(&(cid as u32)) {
                            status.liked = true;
                        }
                    }
                }
            }
            _ => return Err(bad("invalid target type")),
        }
        Ok(Response::new(interactionv1::GetInteractionStatusResponse {
            statuses,
        }))
    }

    async fn list_watched_posts(
        &self,
        request: Request<proto::proto::pagination::PagingRequest>,
    ) -> Result<Response<contentv1::ListPostResponse>, Status> {
        let user_id = operator_of(&request)?;
        let (rows, total) = fetch_paged(
            &self.state.db,
            post_watches::Entity::find().filter(post_watches::Column::UserId.eq(user_id)),
            &request.into_inner(),
        )
        .await
        .map_err(|e| Status::internal(e.message))?;
        let mut items = Vec::with_capacity(rows.len());
        for row in rows {
            let Some(post_id) = row.post_id else { continue };
            // A watched post that no longer resolves drops out of the
            // page instead of failing it (the reference logs and skips).
            let Ok(post) = post_repo::post_by_id(&self.state.db, post_id).await else {
                continue;
            };
            let Ok((translations, category_ids, tag_ids)) =
                post_repo::post_relations(&self.state.db, post_id).await
            else {
                continue;
            };
            items.push(crate::service::post_service::post_proto(
                post,
                translations,
                category_ids,
                tag_ids,
            ));
        }
        Ok(Response::new(contentv1::ListPostResponse {
            items,
            total: total as i64,
        }))
    }

    async fn get_counts(
        &self,
        request: Request<interactionv1::GetCountsRequest>,
    ) -> Result<Response<interactionv1::GetCountsResponse>, Status> {
        let req = request.into_inner();
        let mut counts = std::collections::HashMap::new();
        for target_id in req.target_ids {
            let mut map = interactionv1::CountMap::default();
            for metric in req.metrics.clone() {
                let value = read_counter(&self.state.db, "", target_id, metric_num(metric)).await;
                map.counts.push(interactionv1::MetricCount {
                    metric,
                    count: value,
                });
            }
            counts.insert(target_id as u32, map);
        }
        Ok(Response::new(interactionv1::GetCountsResponse { counts }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metric_num_rides_the_proto_ordinals_verbatim() {
        // The counters table is numeric: LIKE=1 / WATCH=2 / VIEW=3 land
        // as themselves (the reference's uint8(metric) pass-through) — a
        // VIEW count never folds onto the LIKE rows the pre-fix reader
        // queried.
        assert_eq!(metric_num(1), 1);
        assert_eq!(metric_num(2), 2);
        assert_eq!(metric_num(3), 3);
        // UNSPECIFIED passes through too, mirroring the reference.
        assert_eq!(metric_num(0), 0);
    }
}

#[cfg(test)]
mod coverage_tests {
    use super::*;
    use crate::test_support::{
        count_row, db_err, post, post_category, post_tag, post_translation, sql_log, state_bare,
        Script,
    };
    use interactionv1::interaction_service_server::InteractionService as _;
    use proto::proto::pagination::PagingRequest;

    fn svc_of(state: &Arc<AppState>) -> InteractionService {
        InteractionService {
            state: Arc::clone(state),
        }
    }

    /// A request carrying the operator identity the BFF forwards.
    fn operator_request<T>(msg: T) -> Request<T> {
        let mut request = Request::new(msg);
        request
            .metadata_mut()
            .insert("x-user-id", "7".parse().unwrap());
        request
    }

    fn like_row(id: i64, post_id: i64) -> post_likes::Model {
        post_likes::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            tenant_id: Some(0),
            user_id: Some(7),
            post_id: Some(post_id),
        }
    }

    fn watch_row(id: i64, post_id: i64) -> post_watches::Model {
        post_watches::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            tenant_id: Some(0),
            user_id: Some(7),
            post_id: Some(post_id),
        }
    }

    fn comment_like_row(id: i64, comment_id: i64) -> comment_likes::Model {
        comment_likes::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            tenant_id: Some(0),
            user_id: Some(7),
            comment_id: Some(comment_id),
        }
    }

    fn counter_row(id: i64, metric: i16, count: i64) -> interaction_counters::Model {
        interaction_counters::Model {
            id,
            created_at: None,
            updated_at: None,
            deleted_at: None,
            tenant_id: Some(0),
            target_type: Some(1),
            target_id: Some(9),
            metric: Some(metric),
            count: Some(count),
        }
    }

    #[tokio::test]
    async fn like_and_unlike_maintain_the_ledger_and_counter() {
        // A fresh like: the ledger insert, the counter insert, the read.
        let state = Script::new()
            .none()
            .q([like_row(1, 9)])
            .none()
            .q([counter_row(2, 1, 1)])
            .q([counter_row(2, 1, 1)])
            .state();
        let svc = svc_of(&state);
        let resp = svc
            .like(operator_request(interactionv1::LikeRequest {
                target_id: 9,
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(resp.liked);
        assert_eq!(resp.like_count, 1);
        let log = sql_log(&state.db);
        assert!(log[0].contains("\"post_likes\""), "{}", log[0]);
        assert!(
            log[1].starts_with("INSERT INTO \"post_likes\""),
            "{}",
            log[1]
        );
        assert!(
            log[3].starts_with("INSERT INTO \"interaction_counters\""),
            "{}",
            log[3]
        );

        // A re-like is the idempotent no-op (only the read runs).
        let state = Script::new()
            .q([like_row(1, 9)])
            .q([counter_row(2, 1, 4)])
            .state();
        let resp = svc_of(&state)
            .like(operator_request(interactionv1::LikeRequest {
                target_id: 9,
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(resp.liked);
        assert_eq!(resp.like_count, 4);

        // Unlike removes the ledger row and rolls the counter back.
        let state = Script::new()
            .q([like_row(1, 9)])
            .exec(1)
            .q([counter_row(2, 1, 1)])
            .q([counter_row(2, 1, 0)])
            .q([counter_row(2, 1, 0)])
            .state();
        let svc = svc_of(&state);
        let resp = svc
            .unlike(operator_request(interactionv1::LikeRequest {
                target_id: 9,
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!resp.liked);
        assert_eq!(resp.like_count, 0);
        let log = sql_log(&state.db);
        assert!(
            log[1].starts_with("DELETE FROM \"post_likes\""),
            "{}",
            log[1]
        );
        assert!(
            log[3].starts_with("UPDATE \"interaction_counters\""),
            "{}",
            log[3]
        );

        // Unlike without a ledger row is the read-only no-op.
        let state = Script::new().none().q([counter_row(2, 1, 0)]).state();
        let resp = svc_of(&state)
            .unlike(operator_request(interactionv1::LikeRequest {
                target_id: 9,
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert!(!resp.liked);
        assert_eq!(resp.like_count, 0);
        // A failing ledger write surfaces as Internal.
        let err = svc_of(&Script::new().none().state())
            .like(operator_request(interactionv1::LikeRequest {
                target_id: 9,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn watch_and_unwatch_mirror_the_like_ledger() {
        // A fresh watch over the post_watches table and the WATCH metric.
        let state = Script::new()
            .none()
            .q([watch_row(1, 9)])
            .none()
            .q([counter_row(2, 2, 1)])
            .q([counter_row(2, 2, 1)])
            .state();
        let svc = svc_of(&state);
        let resp = svc
            .watch(operator_request(interactionv1::WatchRequest { post_id: 9 }))
            .await
            .unwrap()
            .into_inner();
        assert!(resp.watched);
        assert_eq!(resp.watch_count, 1);
        let log = sql_log(&state.db);
        assert!(
            log[1].starts_with("INSERT INTO \"post_watches\""),
            "{}",
            log[1]
        );

        // Unwatch rolls back.
        let state = Script::new()
            .q([watch_row(1, 9)])
            .exec(1)
            .q([counter_row(2, 2, 1)])
            .q([counter_row(2, 2, 0)])
            .q([counter_row(2, 2, 0)])
            .state();
        let resp = svc_of(&state)
            .unwatch(operator_request(interactionv1::WatchRequest { post_id: 9 }))
            .await
            .unwrap()
            .into_inner();
        assert!(!resp.watched);
        assert_eq!(resp.watch_count, 0);
    }

    #[tokio::test]
    async fn get_interaction_status_marks_the_ledger_hits() {
        // posts: liked off post_likes, watched off post_watches.
        let state = Script::new()
            .q([like_row(1, 1)])
            .q([watch_row(2, 2)])
            .state();
        let resp = svc_of(&state)
            .get_interaction_status(operator_request(
                interactionv1::GetInteractionStatusRequest {
                    target_type: 1,
                    target_ids: vec![1, 2],
                },
            ))
            .await
            .unwrap()
            .into_inner();
        let s1 = &resp.statuses[&1];
        assert!(s1.liked && !s1.watched);
        let s2 = &resp.statuses[&2];
        assert!(!s2.liked && s2.watched);

        // comments: liked off comment_likes; watching never applies.
        let state = Script::new().q([comment_like_row(3, 2)]).state();
        let resp = svc_of(&state)
            .get_interaction_status(operator_request(
                interactionv1::GetInteractionStatusRequest {
                    target_type: 2,
                    target_ids: vec![2],
                },
            ))
            .await
            .unwrap()
            .into_inner();
        assert!(resp.statuses[&2].liked && !resp.statuses[&2].watched);

        // An unknown family is a bad request.
        let err = svc_of(&state_bare())
            .get_interaction_status(operator_request(
                interactionv1::GetInteractionStatusRequest {
                    target_type: 0,
                    target_ids: vec![1],
                },
            ))
            .await
            .unwrap_err();
        assert_eq!(err.message(), "invalid target type");
        // The identity rides the metadata — the anonymous is refused.
        let err = svc_of(&state_bare())
            .get_interaction_status(Request::new(interactionv1::GetInteractionStatusRequest {
                target_type: 1,
                ..Default::default()
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unauthenticated);
        // A failing ledger read answers Internal.
        let err = svc_of(&Script::new().q_err(db_err()).state())
            .get_interaction_status(operator_request(
                interactionv1::GetInteractionStatusRequest {
                    target_type: 1,
                    target_ids: vec![1],
                },
            ))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn list_watched_posts_drops_the_vanished() {
        // The page of watch rows resolves each post with its relations.
        let state = Script::new()
            .q([count_row(1)])
            .q([watch_row(1, 5)])
            .q([post(5)])
            .q([post_translation(1, 5)])
            .q([post_category(2, 5, 7)])
            .q([post_tag(3, 5, 9)])
            .state();
        let svc = svc_of(&state);
        let resp = svc
            .list_watched_posts(operator_request(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.total, 1);
        assert_eq!(resp.items[0].id, Some(5));
        assert_eq!(resp.items[0].tag_ids, [9]);

        // A vanished post drops out of the page instead of failing it.
        let state = Script::new()
            .q([count_row(1)])
            .q([watch_row(1, 5)])
            .none()
            .state();
        let resp = svc_of(&state)
            .list_watched_posts(operator_request(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.total, 1);
        assert!(resp.items.is_empty());

        // A failed relations read skips the row too.
        let state = Script::new()
            .q([count_row(1)])
            .q([watch_row(1, 5)])
            .q([post(5)])
            .q_err(db_err())
            .state();
        let resp = svc_of(&state)
            .list_watched_posts(operator_request(PagingRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert!(resp.items.is_empty());
        // The identity rides the metadata — the anonymous is refused.
        let err = svc_of(&state_bare())
            .list_watched_posts(Request::new(PagingRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Unauthenticated);
    }

    #[tokio::test]
    async fn get_counts_reads_each_target_metric_pair() {
        let state = Script::new()
            .q([counter_row(1, 1, 3)])
            .q([counter_row(2, 2, 7)])
            .state();
        let resp = svc_of(&state)
            .get_counts(Request::new(interactionv1::GetCountsRequest {
                target_ids: vec![9],
                metrics: vec![1, 2],
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        let map = &resp.counts[&9];
        assert_eq!(map.counts[0].metric, 1);
        assert_eq!(map.counts[0].count, 3);
        assert_eq!(map.counts[1].metric, 2);
        assert_eq!(map.counts[1].count, 7);

        // A failing read folds onto zero — the face never fails.
        let resp = svc_of(&state_bare())
            .get_counts(Request::new(interactionv1::GetCountsRequest {
                target_ids: vec![9],
                metrics: vec![1],
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.counts[&9].counts[0].count, 0);
    }
}
