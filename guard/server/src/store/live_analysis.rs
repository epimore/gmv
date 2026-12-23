use base_db::sqlx;

use crate::{
    api::v2::control::LiveAiIntent,
    core::{GuardError, GuardResult},
    store::persistent::{CommandRepository, PersistentStore},
};

#[derive(Debug, Clone)]
pub(crate) struct Repository(CommandRepository);

impl Repository {
    pub(crate) fn new(store: &PersistentStore) -> Self {
        Self(store.command_repository())
    }

    pub(crate) async fn insert(&self, row: &LiveAiIntent, now: i64) -> GuardResult<bool> {
        let body = encode(row)?;
        const SQL: &str =
            "INSERT INTO guard_live_analysis(task_id,intent,closed,updated_at_ms) VALUES(?,?,0,?)";
        macro_rules! insert {
            ($store:expr) => {
                sqlx::query(SQL)
                    .bind(&row.task_id)
                    .bind(&body)
                    .bind(now)
                    .execute($store.pool())
                    .await
                    .map(|_| ())
            };
        }
        let result = match &self.0 {
            #[cfg(feature = "db-mysql")]
            CommandRepository::Mysql(store) => insert!(store),
            #[cfg(feature = "db-sqlite")]
            CommandRepository::Sqlite(store) => insert!(store),
        };
        match result {
            Ok(()) => Ok(true),
            Err(error)
                if error
                    .as_database_error()
                    .is_some_and(|cause| cause.is_unique_violation()) =>
            {
                Ok(false)
            }
            Err(error) => Err(db_error(error)),
        }
    }

    pub(crate) async fn save(&self, row: &LiveAiIntent, now: i64) -> GuardResult<()> {
        let body = encode(row)?;
        const SQL: &str = "UPDATE guard_live_analysis SET intent=?,closed=?,updated_at_ms=? WHERE task_id=? AND closed=0";
        macro_rules! save {
            ($store:expr) => {
                sqlx::query(SQL)
                    .bind(&body)
                    .bind(i32::from(row.closed()))
                    .bind(now)
                    .bind(&row.task_id)
                    .execute($store.pool())
                    .await
                    .map(|result| result.rows_affected())
            };
        }
        let affected = match &self.0 {
            #[cfg(feature = "db-mysql")]
            CommandRepository::Mysql(store) => save!(store),
            #[cfg(feature = "db-sqlite")]
            CommandRepository::Sqlite(store) => save!(store),
        }
        .map_err(db_error)?;
        if affected == 0 {
            return Err(GuardError::Conflict(
                "live analysis coordination record is already closed or missing".into(),
            ));
        }
        Ok(())
    }

    pub(crate) async fn get(&self, task_id: &str) -> GuardResult<Option<LiveAiIntent>> {
        const SQL: &str = "SELECT intent FROM guard_live_analysis WHERE task_id=?";
        macro_rules! get {
            ($store:expr) => {
                sqlx::query_scalar::<_, String>(SQL)
                    .bind(task_id)
                    .fetch_optional($store.pool())
                    .await
            };
        }
        let data = match &self.0 {
            #[cfg(feature = "db-mysql")]
            CommandRepository::Mysql(store) => get!(store),
            #[cfg(feature = "db-sqlite")]
            CommandRepository::Sqlite(store) => get!(store),
        }
        .map_err(db_error)?;
        data.as_deref().map(decode).transpose()
    }

    pub(crate) async fn unresolved(&self) -> GuardResult<Vec<LiveAiIntent>> {
        const SQL: &str =
            "SELECT intent FROM guard_live_analysis WHERE closed=0 ORDER BY updated_at_ms,task_id";
        macro_rules! load {
            ($store:expr) => {
                sqlx::query_scalar::<_, String>(SQL)
                    .fetch_all($store.pool())
                    .await
            };
        }
        let data = match &self.0 {
            #[cfg(feature = "db-mysql")]
            CommandRepository::Mysql(store) => load!(store),
            #[cfg(feature = "db-sqlite")]
            CommandRepository::Sqlite(store) => load!(store),
        }
        .map_err(db_error)?;
        data.iter().map(|data| decode(data)).collect()
    }
}

fn encode(row: &LiveAiIntent) -> GuardResult<String> {
    base::serde_json::to_string(row).map_err(db_error)
}

fn decode(value: &str) -> GuardResult<LiveAiIntent> {
    base::serde_json::from_str(value).map_err(db_error)
}

fn db_error(error: impl std::fmt::Display) -> GuardError {
    base::log::error!("action=live_ai_recovery, stage=storage, outcome=failed, reason={error}");
    GuardError::user_visible(
        "live_ai_storage_unavailable",
        "cannot access live analysis coordination records",
        "Video analysis coordination storage is unavailable",
        true,
        Default::default(),
    )
}
