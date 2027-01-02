//! The stats service — dashboard aggregates over the live tables
//! (counts, weekly deltas, day-bucketed trends, top-liked posts,
//! login activity split).

use std::sync::Arc;

use sea_orm::{ConnectionTrait, PaginatorTrait};
use tonic::{Request, Response, Status};

use crate::state::{db_status, AppState};
use store::entities::{comments, posts, sys_users};

use proto::proto::stats::service::v1 as statsv1;

async fn count_of<E>(db: &sea_orm::DatabaseConnection) -> Result<i64, Status>
where
    E: sea_orm::EntityTrait,
    E::Model: sea_orm::FromQueryResult + Send + Sync + 'static,
{
    <E as sea_orm::EntityTrait>::find()
        .count(db)
        .await
        .map(|n| n as i64)
        .map_err(db_status)
}

pub struct StatsService {
    pub state: Arc<AppState>,
}

#[async_trait::async_trait]
impl statsv1::stats_service_server::StatsService for StatsService {
    async fn get_dashboard_overview(
        &self,
        _request: Request<statsv1::GetDashboardOverviewRequest>,
    ) -> Result<Response<statsv1::GetDashboardOverviewResponse>, Status> {
        let db = &self.state.db;
        let week_ago = (chrono::Utc::now() - chrono::Duration::days(7)).fixed_offset();

        let scalar = |sql: &str| {
            let sql = sql.to_string();
            async move {
                let row = db
                    .query_one_raw(sea_orm::Statement::from_string(
                        sea_orm::DatabaseBackend::Postgres,
                        sql,
                    ))
                    .await
                    .map_err(db_status)?
                    .ok_or_else(|| Status::internal("aggregate row missing"))?;
                row.try_get::<i64>("", "n")
                    .map_err(|e| Status::internal(format!("count column: {e}")))
            }
        };

        let user_count = count_of::<sys_users::Entity>(db).await?;
        let post_count = count_of::<posts::Entity>(db).await?;
        let comment_count = count_of::<comments::Entity>(db).await?;
        let interaction_count =
            scalar("SELECT COALESCE(SUM(count), 0)::bigint AS n FROM interaction_counters").await?;
        let new_user_count_week = scalar(&format!(
            "SELECT COUNT(*)::bigint AS n FROM sys_users WHERE created_at >= '{}'",
            week_ago.format("%Y-%m-%d %H:%M:%S%:z")
        ))
        .await?;
        let new_post_count_week = scalar(&format!(
            "SELECT COUNT(*)::bigint AS n FROM posts WHERE created_at >= '{}'",
            week_ago.format("%Y-%m-%d %H:%M:%S%:z")
        ))
        .await?;
        let new_comment_count_week = scalar(&format!(
            "SELECT COUNT(*)::bigint AS n FROM comments WHERE created_at >= '{}'",
            week_ago.format("%Y-%m-%d %H:%M:%S%:z")
        ))
        .await?;
        let new_like_count_week = scalar(&format!(
            "SELECT COALESCE(SUM(count), 0)::bigint AS n FROM interaction_counters \
             WHERE metric = 1 AND updated_at >= '{}'",
            week_ago.format("%Y-%m-%d %H:%M:%S%:z")
        ))
        .await?;
        // 媒体域与内容工作台的概览卡（2026-11 契约批次扩展）。
        let media_asset_count = scalar("SELECT COUNT(*)::bigint AS n FROM media_assets").await?;
        let media_storage_bytes =
            scalar("SELECT COALESCE(SUM(size), 0)::bigint AS n FROM media_assets").await?;
        let new_media_count_week = scalar(&format!(
            "SELECT COUNT(*)::bigint AS n FROM media_assets WHERE created_at >= '{}'",
            week_ago.format("%Y-%m-%d %H:%M:%S%:z")
        ))
        .await?;
        let new_media_storage_bytes_week = scalar(&format!(
            "SELECT COALESCE(SUM(size), 0)::bigint AS n FROM media_assets \
             WHERE created_at >= '{}'",
            week_ago.format("%Y-%m-%d %H:%M:%S%:z")
        ))
        .await?;
        // DB 存枚举名串：comments 用短名（PENDING），posts 用全限定名
        // （POST_STATUS_DRAFT）——两种口径各自与写入侧对齐。
        let pending_comment_count =
            scalar("SELECT COUNT(*)::bigint AS n FROM comments WHERE status = 'PENDING'").await?;
        let draft_post_count =
            scalar("SELECT COUNT(*)::bigint AS n FROM posts WHERE status = 'POST_STATUS_DRAFT'")
                .await?;
        let scheduled_post_count = scalar(
            "SELECT COUNT(*)::bigint AS n FROM posts WHERE status = 'POST_STATUS_SCHEDULED'",
        )
        .await?;
        let published_post_count = scalar(
            "SELECT COUNT(*)::bigint AS n FROM posts WHERE status = 'POST_STATUS_PUBLISHED'",
        )
        .await?;
        // 全站浏览累计 PV：interaction_counters 的 VIEW 口径（metric = 3），
        // 与 get_engagement_distribution 的浏览口径一致。
        let total_views = scalar(
            "SELECT COALESCE(SUM(count), 0)::bigint AS n FROM interaction_counters \
             WHERE metric = 3",
        )
        .await?;

        Ok(Response::new(statsv1::GetDashboardOverviewResponse {
            user_count,
            post_count,
            comment_count,
            interaction_count,
            new_user_count_week,
            new_post_count_week,
            new_comment_count_week,
            new_like_count_week,
            media_asset_count,
            media_storage_bytes,
            new_media_count_week,
            new_media_storage_bytes_week,
            pending_comment_count,
            draft_post_count,
            scheduled_post_count,
            total_views,
            published_post_count,
        }))
    }

    async fn get_content_trend(
        &self,
        request: Request<statsv1::GetContentTrendRequest>,
    ) -> Result<Response<statsv1::GetContentTrendResponse>, Status> {
        let days = request.into_inner().days.clamp(1, 90);
        let db = &self.state.db;
        let mut users = Vec::new();
        let mut posts_trend = Vec::new();
        let mut comments_trend = Vec::new();
        for i in (0..days).rev() {
            let day = (chrono::Utc::now() - chrono::Duration::days(i as i64)).date_naive();
            let bounds = (
                day.and_hms_opt(0, 0, 0).unwrap(),
                (day + chrono::Duration::days(1))
                    .and_hms_opt(0, 0, 0)
                    .unwrap(),
            );
            let day_prefix = day.format("%Y-%m-%d").to_string();
            let rows = db
                .query_all_raw(sea_orm::Statement::from_string(
                    sea_orm::DatabaseBackend::Postgres,
                    format!(
                        "SELECT \
               (SELECT COUNT(*) FROM sys_users WHERE created_at::date::text = '{p}')::bigint AS u, \
                (SELECT COUNT(*) FROM posts WHERE created_at::date::text = '{p}')::bigint AS po, \
                (SELECT COUNT(*) FROM comments WHERE created_at::date::text = '{p}')::bigint AS c",
                        p = day_prefix
                    ),
                ))
                .await
                .map_err(db_status)?;
            let _ = bounds;
            if let Some(row) = rows.first() {
                let u = row.try_get::<i64>("", "u").unwrap_or(0);
                let po = row.try_get::<i64>("", "po").unwrap_or(0);
                let c = row.try_get::<i64>("", "c").unwrap_or(0);
                let date = day.format("%Y-%m-%d").to_string();
                users.push(statsv1::DailyCount {
                    date: date.clone(),
                    value: u,
                });
                posts_trend.push(statsv1::DailyCount {
                    date: date.clone(),
                    value: po,
                });
                comments_trend.push(statsv1::DailyCount { date, value: c });
            }
        }
        Ok(Response::new(statsv1::GetContentTrendResponse {
            users,
            posts: posts_trend,
            comments: comments_trend,
        }))
    }

    async fn get_interaction_stats(
        &self,
        request: Request<statsv1::GetInteractionStatsRequest>,
    ) -> Result<Response<statsv1::GetInteractionStatsResponse>, Status> {
        let top_n = request.into_inner().top_n.clamp(1, 50) as u64;
        let db = &self.state.db;

        let totals = db
            .query_one_raw(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                "SELECT \
                   COALESCE(SUM(count) FILTER (WHERE metric = 1), 0)::bigint AS likes, \
                   COALESCE(SUM(count) FILTER (WHERE metric = 2), 0)::bigint AS watches, \
                   COALESCE(SUM(count) FILTER (WHERE metric = 3), 0)::bigint AS views \
                 FROM interaction_counters",
            ))
            .await
            .map_err(db_status)?
            .ok_or_else(|| Status::internal("totals row missing"))?;
        let total_likes = totals.try_get::<i64>("", "likes").unwrap_or(0);
        let total_watches = totals.try_get::<i64>("", "watches").unwrap_or(0);
        // 浏览口径（metric = 3 VIEW）——2026-11 契约批次扩展。
        let total_views = totals.try_get::<i64>("", "views").unwrap_or(0);

        let top = db
            .query_all_raw(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!(
                    "SELECT target_id::bigint AS post_id, COALESCE(SUM(count), 0)::bigint AS likes \
                     FROM interaction_counters WHERE metric = 1 \
                     GROUP BY target_id ORDER BY likes DESC LIMIT {top_n}"
                ),
            ))
            .await
            .map_err(db_status)?;
        let top_liked_posts = top
            .into_iter()
            .map(|r| statsv1::InteractionTopItem {
                target_id: r.try_get::<i64>("", "post_id").unwrap_or(0),
                title: r.try_get::<String>("", "title").unwrap_or_default(),
                like_count: r.try_get::<i64>("", "likes").unwrap_or(0),
            })
            .collect();

        // 浏览量降序 TOP N（真实 PV）——标题位与点赞榜同水位（title 列在
        // post_translations，多语言标题回填随统计深化批次一并落地）。
        let top_viewed = db
            .query_all_raw(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!(
                    "SELECT target_id::bigint AS post_id, COALESCE(SUM(count), 0)::bigint AS views \
                     FROM interaction_counters WHERE metric = 3 \
                     GROUP BY target_id ORDER BY views DESC LIMIT {top_n}"
                ),
            ))
            .await
            .map_err(db_status)?;
        let top_viewed_posts: Vec<statsv1::InteractionTopItem> = top_viewed
            .into_iter()
            .map(|r| statsv1::InteractionTopItem {
                target_id: r.try_get::<i64>("", "post_id").unwrap_or(0),
                title: String::new(),
                like_count: r.try_get::<i64>("", "views").unwrap_or(0),
            })
            .collect();

        Ok(Response::new(statsv1::GetInteractionStatsResponse {
            top_liked_posts,
            total_likes,
            total_watches,
            top_viewed_posts,
            total_views,
        }))
    }

    async fn get_login_activity(
        &self,
        request: Request<statsv1::GetLoginActivityRequest>,
    ) -> Result<Response<statsv1::GetLoginActivityResponse>, Status> {
        let days = request.into_inner().days.clamp(1, 90);
        let db = &self.state.db;
        let rows = db
            .query_all_raw(sea_orm::Statement::from_string(
                sea_orm::DatabaseBackend::Postgres,
                format!(
                    "SELECT created_at::date::text AS d, \
                       COUNT(*) FILTER (WHERE success)::bigint AS s, \
                       COUNT(*) FILTER (WHERE NOT success)::bigint AS f, \
                       COUNT(DISTINCT user_id) FILTER (WHERE success)::bigint AS u \
                     FROM sys_login_audit_logs \
                     WHERE created_at >= now() - interval '{days} days' \
                     GROUP BY d ORDER BY d"
                ),
            ))
            .await
            .map_err(db_status)?;
        let (mut success, mut failed, mut active_users) = (Vec::new(), Vec::new(), Vec::new());
        for r in rows {
            let day = r.try_get::<String>("", "d").unwrap_or_default();
            success.push(statsv1::DailyCount {
                date: day.clone(),
                value: r.try_get::<i64>("", "s").unwrap_or(0),
            });
            failed.push(statsv1::DailyCount {
                date: day.clone(),
                value: r.try_get::<i64>("", "f").unwrap_or(0),
            });
            // 当日活跃用户数 = 当日成功登录的去重用户（2026-11 契约批次扩展）。
            active_users.push(statsv1::DailyCount {
                date: day,
                value: r.try_get::<i64>("", "u").unwrap_or(0),
            });
        }
        Ok(Response::new(statsv1::GetLoginActivityResponse {
            success,
            failed,
            active_users,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{count_row, db_err, sql_log, Script};
    use proto::proto::stats::service::v1::stats_service_server::StatsService as _;
    use sea_orm::Value;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    /// The one-scalar raw row (every scalar statement reads the `n` column).
    fn scalar_row(n: i64) -> BTreeMap<String, Value> {
        BTreeMap::from([("n".to_string(), Value::BigInt(Some(n)))])
    }

    /// The content-trend day row (`u` / `po` / `c` columns).
    fn trend_row(u: i64, po: i64, c: i64) -> BTreeMap<String, Value> {
        BTreeMap::from([
            ("u".to_string(), Value::BigInt(Some(u))),
            ("po".to_string(), Value::BigInt(Some(po))),
            ("c".to_string(), Value::BigInt(Some(c))),
        ])
    }

    /// The interaction totals row (`likes` / `watches` / `views`).
    fn totals_row(likes: i64, watches: i64, views: i64) -> BTreeMap<String, Value> {
        BTreeMap::from([
            ("likes".to_string(), Value::BigInt(Some(likes))),
            ("watches".to_string(), Value::BigInt(Some(watches))),
            ("views".to_string(), Value::BigInt(Some(views))),
        ])
    }

    /// A top-list row; the title column is optional (the viewed board
    /// ships none).
    fn top_row(post_id: i64, count: i64, title: Option<&str>) -> BTreeMap<String, Value> {
        let mut m = BTreeMap::from([
            ("post_id".to_string(), Value::BigInt(Some(post_id))),
            ("likes".to_string(), Value::BigInt(Some(count))),
            ("views".to_string(), Value::BigInt(Some(count))),
        ]);
        if let Some(t) = title {
            m.insert("title".to_string(), Value::String(Some(t.to_string())));
        }
        m
    }

    /// The login-activity day row (`d` / `s` / `f` / `u`).
    fn activity_row(day: &str, s: i64, f: i64, u: i64) -> BTreeMap<String, Value> {
        BTreeMap::from([
            ("d".to_string(), Value::String(Some(day.to_string()))),
            ("s".to_string(), Value::BigInt(Some(s))),
            ("f".to_string(), Value::BigInt(Some(f))),
            ("u".to_string(), Value::BigInt(Some(u))),
        ])
    }

    #[tokio::test]
    async fn get_dashboard_overview_aggregates_the_seventeen_scalars() {
        // Three entity counts, then the fourteen raw scalar statements in
        // issue order.
        let state = Script::new()
            .q([count_row(3)])
            .q([count_row(5)])
            .q([count_row(7)])
            .q([scalar_row(100)])
            .q([scalar_row(1)])
            .q([scalar_row(2)])
            .q([scalar_row(3)])
            .q([scalar_row(4)])
            .q([scalar_row(9)])
            .q([scalar_row(1024)])
            .q([scalar_row(3)])
            .q([scalar_row(512)])
            .q([scalar_row(6)])
            .q([scalar_row(2)])
            .q([scalar_row(1)])
            .q([scalar_row(11)])
            .q([scalar_row(60)])
            .state();
        let svc = StatsService {
            state: Arc::clone(&state),
        };
        let resp = svc
            .get_dashboard_overview(Request::new(statsv1::GetDashboardOverviewRequest::default()))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.user_count, 3);
        assert_eq!(resp.post_count, 5);
        assert_eq!(resp.comment_count, 7);
        assert_eq!(resp.interaction_count, 100);
        assert_eq!(resp.new_user_count_week, 1);
        assert_eq!(resp.new_like_count_week, 4);
        assert_eq!(resp.media_asset_count, 9);
        assert_eq!(resp.media_storage_bytes, 1024);
        assert_eq!(resp.pending_comment_count, 6);
        assert_eq!(resp.draft_post_count, 2);
        assert_eq!(resp.scheduled_post_count, 1);
        assert_eq!(resp.published_post_count, 11);
        assert_eq!(resp.total_views, 60);

        let log = sql_log(&state.db);
        assert_eq!(log.len(), 17);
        assert!(log[0].contains("sys_users"), "{}", log[0]);
        assert!(log[3].contains("interaction_counters"), "{}", log[3]);
        assert!(log[13].contains("POST_STATUS_DRAFT"), "{}", log[13]);
        assert!(log[14].contains("POST_STATUS_SCHEDULED"), "{}", log[14]);
        assert!(log[15].contains("POST_STATUS_PUBLISHED"), "{}", log[15]);
        assert!(log[16].contains("metric = 3"), "{}", log[16]);

        // A count failing answers Internal.
        let svc = StatsService {
            state: Script::new().q_err(db_err()).state(),
        };
        let err = svc
            .get_dashboard_overview(Request::new(statsv1::GetDashboardOverviewRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);

        // A scalar statement answering no row is the missing-aggregate
        // error, not a zero.
        let svc = StatsService {
            state: Script::new()
                .q([count_row(1)])
                .q([count_row(1)])
                .q([count_row(1)])
                .none()
                .state(),
        };
        let err = svc
            .get_dashboard_overview(Request::new(statsv1::GetDashboardOverviewRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
        assert_eq!(err.message(), "aggregate row missing");
    }

    #[tokio::test]
    async fn get_content_trend_buckets_per_day() {
        // Two days: one raw statement each, newest first.
        let state = Script::new()
            .q([trend_row(1, 2, 3)])
            .q([trend_row(4, 5, 6)])
            .state();
        let svc = StatsService {
            state: Arc::clone(&state),
        };
        let resp = svc
            .get_content_trend(Request::new(statsv1::GetContentTrendRequest { days: 2 }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.users.len(), 2);
        assert_eq!(resp.posts.len(), 2);
        assert_eq!(resp.comments.len(), 2);
        // The loop walks i = 1, 0 — yesterday first (consuming mock rows in order).
        assert_eq!(resp.users[0].value, 1);
        assert_eq!(resp.users[1].value, 4);
        assert_eq!(resp.posts[1].value, 5);
        assert_eq!(resp.comments[0].value, 3);
        for point in resp.users.iter().chain(resp.posts.iter()) {
            assert_eq!(point.date.len(), 10, "{}", point.date);
        }

        // days clamps onto at least one statement.
        let state = Script::new().q([trend_row(0, 0, 0)]).state();
        let svc = StatsService {
            state: Arc::clone(&state),
        };
        let resp = svc
            .get_content_trend(Request::new(statsv1::GetContentTrendRequest { days: 0 }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.users.len(), 1);
        assert_eq!(sql_log(&state.db).len(), 1);

        // The raw statement failing answers Internal.
        let svc = StatsService {
            state: Script::new().q_err(db_err()).state(),
        };
        let err = svc
            .get_content_trend(Request::new(statsv1::GetContentTrendRequest { days: 1 }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn get_interaction_stats_reads_totals_and_both_boards() {
        let state = Script::new()
            .q([totals_row(10, 4, 30)])
            .q([top_row(1, 7, Some("标题"))])
            .q([top_row(2, 20, None)])
            .state();
        let svc = StatsService {
            state: Arc::clone(&state),
        };
        let resp = svc
            .get_interaction_stats(Request::new(statsv1::GetInteractionStatsRequest {
                top_n: 5,
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.total_likes, 10);
        assert_eq!(resp.total_watches, 4);
        assert_eq!(resp.total_views, 30);
        assert_eq!(resp.top_liked_posts.len(), 1);
        assert_eq!(resp.top_liked_posts[0].target_id, 1);
        assert_eq!(resp.top_liked_posts[0].title, "标题");
        assert_eq!(resp.top_liked_posts[0].like_count, 7);
        // The viewed board carries no title — the absent column folds to "".
        assert_eq!(resp.top_viewed_posts.len(), 1);
        assert_eq!(resp.top_viewed_posts[0].target_id, 2);
        assert_eq!(resp.top_viewed_posts[0].title, "");
        assert_eq!(resp.top_viewed_posts[0].like_count, 20);

        // The totals row missing is the internal error.
        let svc = StatsService {
            state: Script::new().none().state(),
        };
        let err = svc
            .get_interaction_stats(Request::new(statsv1::GetInteractionStatsRequest {
                top_n: 5,
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
        assert_eq!(err.message(), "totals row missing");

        // The boards failing answers Internal.
        let svc = StatsService {
            state: Script::new()
                .q([totals_row(1, 1, 1)])
                .q_err(db_err())
                .state(),
        };
        let err = svc
            .get_interaction_stats(Request::new(statsv1::GetInteractionStatsRequest {
                top_n: 5,
            }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }

    #[tokio::test]
    async fn get_login_activity_splits_the_daily_buckets() {
        let state = Script::new()
            .q([
                activity_row("2027-01-01", 5, 2, 3),
                activity_row("2027-01-02", 1, 0, 1),
            ])
            .state();
        let svc = StatsService {
            state: Arc::clone(&state),
        };
        let resp = svc
            .get_login_activity(Request::new(statsv1::GetLoginActivityRequest { days: 7 }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(resp.success.len(), 2);
        assert_eq!(resp.failed.len(), 2);
        assert_eq!(resp.active_users.len(), 2);
        assert_eq!(resp.success[0].date, "2027-01-01");
        assert_eq!(resp.success[0].value, 5);
        assert_eq!(resp.failed[0].value, 2);
        assert_eq!(resp.active_users[1].value, 1);

        // The raw statement failing answers Internal.
        let svc = StatsService {
            state: Script::new().q_err(db_err()).state(),
        };
        let err = svc
            .get_login_activity(Request::new(statsv1::GetLoginActivityRequest { days: 7 }))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::Internal);
    }
}
