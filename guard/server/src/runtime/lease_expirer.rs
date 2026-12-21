use std::time::Duration;

use base::exception::GlobalResult;
use base::utils::rt::GlobalRuntime;

use crate::lease::LeaseService;
use crate::store::InMemoryGuardStore;

pub fn spawn(
    runtime: &GlobalRuntime,
    store: InMemoryGuardStore,
) -> GlobalResult<base::tokio::task::JoinHandle<()>> {
    let cancel = runtime.cancel.clone();
    runtime.spawn("guard-lease-expirer", async move {
        let mut interval = base::tokio::time::interval(Duration::from_secs(1));
        interval.set_missed_tick_behavior(base::tokio::time::MissedTickBehavior::Delay);
        loop {
            base::tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {}
            }
            let expired = LeaseService::new(store.clone()).expire_due(now_ms());
            if !expired.is_empty() {
                base::log::debug!("guard allocation leases expired: {}", expired.join(","));
            }
        }
    })
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| {
            duration.as_millis().min(i64::MAX as u128) as i64
        })
}

pub fn spawn_ai_reconciler(
    runtime: &GlobalRuntime,
    store: InMemoryGuardStore,
) -> GlobalResult<base::tokio::task::JoinHandle<()>> {
    use crate::api::v2::control::BusinessControl;
    use crate::core::{ConnectionState, NodeKind, RouteState};
    let cancel = runtime.cancel.clone();
    runtime.spawn("guard-ai-reconcile", async move {
        let control = BusinessControl::new(store.clone());
        let mut cursor = String::new();
        let mut interval = base::tokio::time::interval(Duration::from_secs(3));
        interval.set_missed_tick_behavior(base::tokio::time::MissedTickBehavior::Skip);
        loop {
            base::tokio::select! {
                _ = cancel.cancelled() => break,
                _ = interval.tick() => {}
            }
            let mut tasks = store
                .routes()
                .into_iter()
                .filter(|r| {
                    r.resource_id.starts_with("ai-")
                        && r.state != RouteState::Closed
                        && store.get_node(&r.node_id).is_some_and(|node| {
                            node.identity.kind == NodeKind::Avai
                                && node.connection == ConnectionState::Connected
                                && node.identity.instance_id == r.instance_id
                        })
                })
                .map(|r| r.resource_id)
                .collect::<Vec<_>>();
            tasks.sort_unstable();
            let start = tasks.partition_point(|id| id <= &cursor);
            tasks.rotate_left(start);
            tasks.truncate(16);
            if let Some(last) = tasks.last() {
                cursor.clone_from(last);
            }
            let control = &control;
            let queries = tasks.iter().map(|task| async move {
                let response =
                    base::tokio::time::timeout(Duration::from_secs(2), control.query_ai(task))
                        .await;
                if !matches!(response, Ok(Ok(_))) {
                    base::log::debug!("AI reconciliation deferred: task_id={}", task);
                }
            });
            base::tokio::select! {
                _ = cancel.cancelled() => break,
                _ = base::futures::future::join_all(queries) => {}
            }
        }
    })
}
