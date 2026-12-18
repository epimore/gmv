use super::{InMemoryGuardStore, persistent::CommandRepository};
use crate::{
    api::v2::control::{BusinessControl, GbSnapshotResult},
    core::{GuardError, GuardResult},
};
use base::{
    exception::GlobalResult,
    tokio::{self, sync::Mutex, task::JoinHandle},
    utils::rt::GlobalRuntime,
};
use sha2::{Digest, Sha256};
use std::{
    collections::HashMap,
    sync::{Arc, Weak},
    time::Duration,
};

macro_rules! db {
    ($repo:expr,$pool:ident,$query:expr) => {
        match $repo {
            #[cfg(feature = "db-mysql")]
            CommandRepository::Mysql(store) => {
                let $pool = store.pool();
                $query
            }
            #[cfg(feature = "db-sqlite")]
            CommandRepository::Sqlite(store) => {
                let $pool = store.pool();
                $query
            }
        }
        .map_err(storage)?
    };
}

fn storage(err: impl std::fmt::Display) -> GuardError {
    base::log::error!("capture storage failure: {err}");
    GuardError::Conflict("capture persistence unavailable".into())
}
fn now() -> i64 {
    base::chrono::Utc::now().timestamp_millis()
}

fn operation_key(source: &str, caller: &str, id: &str) -> GuardResult<String> {
    Ok(hex::encode(Sha256::digest(
        base::serde_json::to_vec(&(source, caller, id)).map_err(storage)?,
    )))
}

type Channels = HashMap<(String, String), Weak<Mutex<()>>>;
#[derive(Debug, Clone, Default)]
pub(crate) struct CaptureService {
    pub repository: Option<CommandRepository>,
    channels: Arc<parking_lot::Mutex<Channels>>,
}

pub(crate) struct Capture<'a> {
    pub id: &'a str,
    pub device: &'a str,
    pub channel: &'a str,
    pub count: u32,
    pub interval: u32,
    pub source: &'static str,
    pub caller: &'a str,
    pub expires_ms: i64,
}

impl CaptureService {
    fn channel(&self, device: &str, channel: &str) -> GuardResult<Arc<Mutex<()>>> {
        let mut channels = self.channels.lock();
        channels.retain(|_, v| v.strong_count() != 0);
        let key = (device.to_owned(), channel.to_owned());
        if let Some(lock) = channels.get(&key).and_then(Weak::upgrade) {
            if Arc::strong_count(&lock) > 16 {
                return Err(GuardError::Capacity("channel capture queue full".into()));
            }
            return Ok(lock);
        }
        if channels.len() >= 256 {
            return Err(GuardError::Capacity("capture capacity exceeded".into()));
        }
        let lock = Arc::new(Mutex::new(()));
        channels.insert(key, Arc::downgrade(&lock));
        Ok(lock)
    }

    pub(crate) async fn execute(
        &self,
        control: &BusinessControl,
        cmd: Capture<'_>,
    ) -> GuardResult<GbSnapshotResult> {
        super::command::validate_request_id(cmd.id)?;
        if cmd.count > 255
            || cmd.interval > 255
            || [cmd.device, cmd.channel]
                .iter()
                .any(|v| v.trim().is_empty() || v.len() > 128 || *v != v.trim())
        {
            return Err(GuardError::InvalidConfig(
                "invalid capture target, count or interval".into(),
            ));
        }
        let lock = self.channel(cmd.device, cmd.channel)?;
        // The FIFO lock reserves the next turn for queued commands. Local ticks never wait.
        let _guard = if cmd.source == "local" {
            lock.try_lock()
                .map_err(|_| GuardError::Capacity("capture channel busy".into()))?
        } else {
            tokio::time::timeout(Duration::from_secs(10), lock.lock())
                .await
                .map_err(|_| GuardError::Capacity("capture queue timeout".into()))?
        };
        let key = operation_key(cmd.source, cmd.caller, cmd.id)?;
        let started = now();
        if started >= cmd.expires_ms {
            return Err(GuardError::Conflict("capture command expired".into()));
        }
        if let Some(repo) = &self.repository {
            if let Some(prior) = repo.capture_record(&key).await? {
                if prior.device_id != cmd.device
                    || prior.channel_id != cmd.channel
                    || prior.image_count != i64::from(cmd.count)
                    || prior.interval_sec != i64::from(cmd.interval)
                {
                    return Err(GuardError::Conflict(
                        "capture identity reused for different parameters".into(),
                    ));
                }
                return prior
                    .result_body
                    .map(|v| base::serde_json::from_str(&v).map_err(storage))
                    .unwrap_or_else(|| {
                        Err(GuardError::Conflict(format!(
                            "capture already submitted ({})",
                            prior.state
                        )))
                    });
            }
            let busy = db!(repo, p, sqlx::query_scalar::<_,i64>("SELECT 1 FROM guard_capture_operation WHERE device_id=? AND channel_id=? AND state IN ('PENDING','UNKNOWN') AND deadline_ms>? LIMIT 1")
                .bind(cmd.device).bind(cmd.channel).bind(started).fetch_optional(p).await);
            if busy.is_some() {
                return Err(GuardError::Capacity(
                    "previous capture outcome pending".into(),
                ));
            }
            db!(repo, p, sqlx::query("INSERT INTO guard_capture_operation(operation_key,operation_id,source_kind,device_id,channel_id,image_count,interval_sec,started_ms,deadline_ms,state) VALUES(?,?,?,?,?,?,?,?,?,'PENDING')")
                .bind(&key).bind(cmd.id).bind(cmd.source).bind(cmd.device).bind(cmd.channel).bind(i64::from(cmd.count)).bind(i64::from(cmd.interval)).bind(started).bind(started+65_000).execute(p).await.map(|r|r.rows_affected()));
        }
        let result =
            tokio::time::timeout(Duration::from_secs(60), control.dispatch_snapshot(&cmd)).await;
        let (state, outcome) = match result {
            Ok(Ok(v)) => ("SUCCEEDED", Ok(v)),
            Ok(Err(e)) => {
                let unknown = matches!(&e,GuardError::UserVisible{code,..} if code=="node_rpc_timeout" || code=="node_rpc_unavailable");
                (if unknown { "UNKNOWN" } else { "FAILED" }, Err(e))
            }
            Err(_) => (
                "UNKNOWN",
                Err(GuardError::Conflict(
                    "capture deadline elapsed, outcome unknown".into(),
                )),
            ),
        };
        if let Some(repo) = &self.repository {
            let body = outcome
                .as_ref()
                .ok()
                .map(base::serde_json::to_string)
                .transpose()
                .map_err(storage)?;
            db!(repo, p, sqlx::query("UPDATE guard_capture_operation SET state=?, result_body=? WHERE operation_key=? AND state='PENDING'")
                .bind(state).bind(body.as_deref()).bind(&key).execute(p).await.map(|r|r.rows_affected()));
        }
        outcome
    }
}

#[derive(sqlx::FromRow)]
struct Record {
    device_id: String,
    channel_id: String,
    image_count: i64,
    interval_sec: i64,
    state: String,
    result_body: Option<String>,
}

#[derive(Debug, Clone, sqlx::FromRow, base::serde::Serialize)]
#[serde(crate = "base::serde")]
pub(crate) struct Schedule {
    pub device_id: String,
    pub channel_id: String,
    pub revision: i64,
    #[serde(skip)]
    request_id: String,
    #[sqlx(try_from = "i64")]
    pub enabled: Flag,
    pub interval_sec: i64,
    pub next_ms: i64,
    pub last_ms: i64,
    pub last_state: String,
}

#[derive(Debug, Clone, Copy, base::serde::Serialize)]
#[serde(crate = "base::serde", transparent)]
pub(crate) struct Flag(bool);
impl TryFrom<i64> for Flag {
    type Error = std::io::Error;
    fn try_from(v: i64) -> Result<Self, Self::Error> {
        match v {
            0 => Ok(Self(false)),
            1 => Ok(Self(true)),
            _ => Err(std::io::Error::other("invalid capture flag")),
        }
    }
}
#[derive(base::serde::Deserialize)]
#[serde(crate = "base::serde", deny_unknown_fields)]
pub(crate) struct ScheduleUpdate {
    pub request_id: String,
    pub revision: i64,
    pub enabled: bool,
    pub interval_sec: i64,
}

impl CommandRepository {
    pub(crate) async fn capture_status(
        &self,
        source: &str,
        caller: &str,
        id: &str,
        d: &str,
        c: &str,
    ) -> GuardResult<base::serde_json::Value> {
        let row = self
            .capture_record(&operation_key(source, caller, id)?)
            .await?
            .filter(|r| r.device_id == d && r.channel_id == c)
            .ok_or_else(|| GuardError::NotFound("capture operation".into()))?;
        let result: GbSnapshotResult = row
            .result_body
            .map(|v| base::serde_json::from_str(&v))
            .transpose()
            .map_err(storage)?
            .unwrap_or_default();
        Ok(
            base::serde_json::json!({"operation_id":id,"device_id":d,"channel_id":c,"state":row.state,
            "session_id":result.session_id,"session_node_id":result.session_node_id,"image_ids":result.image_ids}),
        )
    }

    async fn capture_record(&self, key: &str) -> GuardResult<Option<Record>> {
        Ok(db!(self, p, sqlx::query_as::<_,Record>("SELECT device_id,channel_id,image_count,interval_sec,state,result_body FROM guard_capture_operation WHERE operation_key=?").bind(key).fetch_optional(p).await))
    }
    pub(crate) async fn schedule(&self, d: &str, c: &str) -> GuardResult<Schedule> {
        Ok(db!(
            self,
            p,
            sqlx::query_as::<_, Schedule>(
                "SELECT device_id,channel_id,revision,request_id,enabled,interval_sec,next_ms,last_ms,last_state FROM guard_capture_schedule WHERE device_id=? AND channel_id=?"
            )
            .bind(d)
            .bind(c)
            .fetch_optional(p)
            .await
        )
        .unwrap_or_else(|| Schedule {
            device_id: d.into(),
            channel_id: c.into(),
            revision: 0,
            request_id: String::new(),
            enabled: Flag(false),
            interval_sec: 30,
            next_ms: 0,
            last_ms: 0,
            last_state: "idle".into(),
        }))
    }

    pub(crate) async fn set_schedule(
        &self,
        d: &str,
        c: &str,
        u: &ScheduleUpdate,
    ) -> GuardResult<Schedule> {
        super::command::validate_request_id(&u.request_id)?;
        if !(5..=86400).contains(&u.interval_sec)
            || [d, c]
                .iter()
                .any(|s| s.is_empty() || s.len() > 128 || *s != s.trim())
        {
            return Err(GuardError::InvalidConfig(
                "capture interval must be 5..86400 seconds and target must be valid".into(),
            ));
        }
        let old = self.schedule(d, c).await?;
        if old.request_id == u.request_id
            && old.revision == u.revision.saturating_add(1)
            && old.enabled.0 == u.enabled
            && old.interval_sec == u.interval_sec
        {
            return Ok(old);
        }
        if old.revision != u.revision || old.request_id == u.request_id {
            return Err(GuardError::Conflict("stale capture schedule".into()));
        }
        let next = if u.enabled {
            now() + u.interval_sec * 1000
        } else {
            0
        };
        let changed = if old.revision == 0 {
            db!(self, p, sqlx::query("INSERT INTO guard_capture_schedule(device_id,channel_id,revision,request_id,enabled,interval_sec,next_ms,last_ms,last_state) VALUES(?,?,1,?,?,?,?,0,'idle')")
                .bind(d).bind(c).bind(&u.request_id).bind(i64::from(u.enabled)).bind(u.interval_sec).bind(next).execute(p).await.map(|r|r.rows_affected()))
        } else {
            db!(self, p, sqlx::query("UPDATE guard_capture_schedule SET revision=revision+1,request_id=?,enabled=?,interval_sec=?,next_ms=? WHERE device_id=? AND channel_id=? AND revision=?")
                .bind(&u.request_id).bind(i64::from(u.enabled)).bind(u.interval_sec).bind(next).bind(d).bind(c).bind(u.revision).execute(p).await.map(|r|r.rows_affected()))
        };
        if changed != 1 {
            return Err(GuardError::Conflict("stale capture schedule".into()));
        }
        self.schedule(d, c).await
    }
    async fn expire_captures(&self, time: i64) -> GuardResult<()> {
        db!(self, p, sqlx::query("UPDATE guard_capture_operation SET state='UNKNOWN' WHERE deadline_ms<=? AND state='PENDING'").bind(time).execute(p).await.map(|r|r.rows_affected()));
        db!(self, p, sqlx::query("UPDATE guard_capture_schedule SET last_state='unknown' WHERE last_state='running' AND last_ms<?").bind(time - 65_000).execute(p).await.map(|r|r.rows_affected()));
        db!(
            self,
            p,
            sqlx::query("DELETE FROM guard_capture_operation WHERE started_ms<?")
                .bind(time - 7 * 86_400_000)
                .execute(p)
                .await
                .map(|r| r.rows_affected())
        );
        Ok(())
    }
    async fn due(&self, time: i64) -> GuardResult<Vec<Schedule>> {
        Ok(db!(self, p, sqlx::query_as::<_,Schedule>("SELECT device_id,channel_id,revision,request_id,enabled,interval_sec,next_ms,last_ms,last_state FROM guard_capture_schedule WHERE enabled=1 AND next_ms<=? ORDER BY next_ms,device_id,channel_id LIMIT 8").bind(time).fetch_all(p).await))
    }
    async fn tick(
        &self,
        store: &InMemoryGuardStore,
        plan: &Schedule,
        time: i64,
    ) -> GuardResult<()> {
        let d = &plan.device_id;
        let c = &plan.channel_id;
        let changed = db!(self, p, sqlx::query("UPDATE guard_capture_schedule SET next_ms=?, last_ms=?, last_state='running' WHERE device_id=? AND channel_id=? AND enabled=1 AND revision=? AND next_ms=? AND next_ms<=?")
            .bind(time+plan.interval_sec*1000).bind(time).bind(d).bind(c).bind(plan.revision).bind(plan.next_ms).bind(time).execute(p).await.map(|r|r.rows_affected()));
        if changed == 0 {
            return Ok(());
        }
        let id = format!(
            "local-{}-{}-{}",
            hex::encode(Sha256::digest(format!("{d}:{c}"))),
            plan.revision,
            plan.next_ms
        );
        let result = store
            .captures
            .execute(
                &BusinessControl::new(store.clone()),
                Capture {
                    id: &id,
                    device: d,
                    channel: c,
                    count: 1,
                    interval: 0,
                    source: "local",
                    caller: "guard",
                    expires_ms: time + 5000,
                },
            )
            .await;
        let state = match result {
            Ok(_) => "succeeded",
            Err(GuardError::Capacity(_)) => "skipped",
            Err(err) => {
                base::log::warn!("local capture failed: operation_id={id}, reason={err}");
                "failed"
            }
        };
        db!(self, p, sqlx::query("UPDATE guard_capture_schedule SET last_state=? WHERE device_id=? AND channel_id=? AND last_ms=?")
            .bind(state).bind(d).bind(c).bind(time).execute(p).await.map(|r|r.rows_affected()));
        Ok(())
    }
}

pub(crate) fn spawn_scheduler(
    runtime: &GlobalRuntime,
    store: InMemoryGuardStore,
    repo: CommandRepository,
) -> GlobalResult<JoinHandle<()>> {
    let cancel = runtime.cancel.clone();
    use base::futures::{StreamExt, stream::FuturesUnordered};
    runtime.spawn("guard-capture-scheduler", async move {
        let mut cleanup = 0;
        let mut jobs = FuturesUnordered::new();
        let mut clock = tokio::time::interval(Duration::from_secs(1));
        clock.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => break,
                result = jobs.next(), if !jobs.is_empty() => {
                    if let Some(Err(err)) = result {
                        base::log::error!("capture tick failed: {err}");
                    }
                }
                _ = clock.tick() => {
                    let time = now();
                    if time >= cleanup {
                        if let Err(err) = repo.expire_captures(time).await {
                            base::log::error!("capture cleanup failed: {err}");
                        }
                        cleanup = time + 60_000;
                    }
                    if jobs.len() >= 8 {continue}
                    match repo.due(time).await {
                        Ok(plans) => {
                            for plan in plans.into_iter().take(8 - jobs.len()) {
                                let store = &store;
                                let repo = &repo;
                                jobs.push(async move {repo.tick(store, &plan, time).await});
                            }
                        }
                        Err(err) => base::log::error!("capture schedule query failed: {err}"),
                    }
                }
            }
        }
        // Stop taking work before draining the bounded RPCs already in flight.
        while let Some(result) = jobs.next().await {
            if let Err(err) = result {
                base::log::error!("capture shutdown failed: {err}");
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn exercise(repo: CommandRepository) -> GuardResult<()> {
        let mut store = InMemoryGuardStore::default();
        store.captures.repository = Some(repo.clone());
        let d = "gmv-test-capture";
        let c = "test-camera";
        let plan = repo.schedule(d, c).await.unwrap();
        assert!(!plan.enabled.0);
        let mut update = ScheduleUpdate {
            request_id: "test-first".into(),
            revision: 0,
            enabled: true,
            interval_sec: 1,
        };
        assert!(repo.set_schedule(d, c, &update).await.is_err());
        update.interval_sec = 30;
        let a = repo.set_schedule(d, c, &update).await.unwrap();
        assert!(a.enabled.0);
        assert_eq!(
            repo.set_schedule(d, c, &update).await.unwrap().next_ms,
            a.next_ms
        );
        assert!(repo.due(a.next_ms - 1).await.unwrap().is_empty());
        let time = a.next_ms + 90_000;
        let due = repo.due(time).await.unwrap();
        assert_eq!(due.len(), 1);
        let lock = store.captures.channel(d, c).unwrap();
        let busy = lock.lock().await;
        repo.tick(&store, &due[0], time).await.unwrap();
        drop(busy);
        repo.tick(&store, &due[0], time).await.unwrap();
        let after = repo.schedule(d, c).await.unwrap();
        assert_eq!(after.last_state, "skipped");
        assert_eq!(after.next_ms, time + 30_000);
        update.request_id = "test-second".into();
        update.enabled = false;
        assert!(repo.set_schedule(d, c, &update).await.is_err());
        update.revision = a.revision;
        repo.set_schedule(d, c, &update).await.unwrap();
        repo.tick(&store, &after, after.next_ms).await.unwrap();
        assert!(repo.due(i64::MAX).await.unwrap().is_empty());
        let command = || Capture {
            id: "test-cmd",
            device: d,
            channel: c,
            count: 1,
            interval: 0,
            source: "http",
            caller: "test",
            expires_ms: i64::MAX,
        };
        let control = BusinessControl::new(store);
        assert!(control.capture(command()).await.is_err());
        let stored = GbSnapshotResult {
            operation_id: "test-cmd".into(),
            device_id: d.into(),
            channel_id: c.into(),
            session_id: "test-session".into(),
            session_node_id: "test-node".into(),
            image_ids: vec!["1".into(), "2".into()],
        };
        let body = base::serde_json::to_string(&stored).unwrap();
        let rows = db!(&repo, p, sqlx::query("UPDATE guard_capture_operation SET state='SUCCEEDED',result_body=? WHERE operation_id='test-cmd'").bind(&body).execute(p).await.map(|r|r.rows_affected()));
        assert_eq!(rows, 1);
        assert_eq!(
            repo.capture_status("http", "test", "test-cmd", d, c)
                .await?["state"],
            "SUCCEEDED"
        );
        assert!(
            repo.capture_status("http", "another", "test-cmd", d, c)
                .await
                .is_err()
        );
        let mut recovered = InMemoryGuardStore::default();
        recovered.captures.repository = Some(repo);
        let restarted = BusinessControl::new(recovered);
        assert_eq!(restarted.capture(command()).await.unwrap(), stored);
        assert!(
            restarted
                .capture(Capture {
                    count: 2,
                    ..command()
                })
                .await
                .is_err()
        );
        assert!(
            restarted
                .capture(Capture {
                    expires_ms: 1,
                    ..command()
                })
                .await
                .is_err()
        );
        Ok(())
    }

    #[cfg(feature = "db-sqlite")]
    #[tokio::test]
    async fn sqlite_capture_contract() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        let store = crate::store::sqlite::SqliteStore::new(pool);
        store.migrate().await.unwrap();
        store.migrate().await.unwrap();
        exercise(CommandRepository::Sqlite(store)).await.unwrap();
    }

    #[cfg(feature = "db-mysql")]
    #[tokio::test]
    #[ignore = "requires GMV_TEST_MYSQL_URL"]
    async fn mysql_capture_contract() {
        let url = std::env::var("GMV_TEST_MYSQL_URL").unwrap();
        let pool = sqlx::mysql::MySqlPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        let ddl = crate::store::migration::MYSQL_0010
            .replace("CREATE TABLE IF NOT EXISTS", "CREATE TEMPORARY TABLE");
        sqlx::raw_sql(sqlx::AssertSqlSafe(ddl))
            .execute(&pool)
            .await
            .unwrap();
        exercise(CommandRepository::Mysql(
            crate::store::mysql::MysqlStore::new(pool.clone()),
        ))
        .await
        .unwrap();
        pool.close().await;
    }
}
