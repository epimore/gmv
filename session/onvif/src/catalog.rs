use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base_db::dbx::DatabasePoolConfig;
use base_db::dbx::sqlitex::{SqliteConnectionConfig, build_sqlite_pool};
use base_db::sqlx::{self, Row, Sqlite, SqlitePool, Transaction};
use gmv_protocol::session::onvif::v1::{Device, ProfileRebind};
use oxvif::DeviceInfo;
use prost::Message as _;
use tonic::Status;
use uuid::Uuid;

use crate::device::Inventory;

#[cfg(test)]
mod tests;

#[derive(Clone)]
pub(crate) struct Catalog(SqlitePool);

pub(crate) struct Record {
    pub snapshot: Device,
    pub address: String,
    pub credential_ref: String,
    pub version: i64,
    serial: String,
}

impl Catalog {
    pub async fn open(path: &Path) -> Result<Self, Status> {
        let mut connection = SqliteConnectionConfig::new(path);
        connection.busy_timeout = Duration::from_secs(2);
        let pool = build_sqlite_pool(
            connection,
            DatabasePoolConfig {
                max_size: 4,
                connection_timeout: Duration::from_secs(2),
                ..DatabasePoolConfig::default()
            },
        )
        .map_err(|_| Status::internal("ONVIF catalog pool configuration failed"))?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS onvif_device (
                device_id TEXT PRIMARY KEY,
                manufacturer TEXT NOT NULL,
                model TEXT NOT NULL,
                serial TEXT NOT NULL,
                address TEXT NOT NULL UNIQUE,
                credential_ref TEXT NOT NULL,
                snapshot BLOB NOT NULL,
                stale INTEGER NOT NULL DEFAULT 0 CHECK (stale IN (0, 1)),
                version INTEGER NOT NULL DEFAULT 1,
                UNIQUE (manufacturer, model, serial)
            )",
        )
        .execute(&pool)
        .await
        .map_err(db_error)?;
        let mut tx = pool.begin_with("BEGIN IMMEDIATE").await.map_err(db_error)?;
        sqlx::query(
            "CREATE TABLE IF NOT EXISTS onvif_profile_binding (
            device_id TEXT NOT NULL REFERENCES onvif_device(device_id),
            media_version INTEGER NOT NULL,
            profile_id TEXT NOT NULL,
            channel_id TEXT NOT NULL,
            PRIMARY KEY (device_id, media_version, profile_id)
        )",
        )
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
        let rows = sqlx::query("SELECT snapshot, stale FROM onvif_device")
            .fetch_all(&mut *tx)
            .await
            .map_err(db_error)?;
        for row in rows {
            record_bindings(&mut tx, &decode(&row)?, None).await?;
        }
        tx.commit().await.map_err(db_error)?;
        Ok(Self(pool))
    }

    pub(crate) fn pool(&self) -> &SqlitePool {
        &self.0
    }

    pub async fn close(&self) {
        self.0.close().await;
    }

    pub async fn enroll(
        &self,
        address: &str,
        credential_ref: &str,
        inventory: Inventory,
    ) -> Result<Device, Status> {
        let mut tx = self
            .0
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(db_error)?;
        let devices: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM onvif_device")
            .fetch_one(&mut *tx)
            .await
            .map_err(db_error)?;
        let physical = sqlx::query(
            "SELECT snapshot, stale, address, credential_ref FROM onvif_device
                WHERE manufacturer = ? AND model = ? AND serial = ?",
        )
        .bind(&inventory.info.manufacturer)
        .bind(&inventory.info.model)
        .bind(&inventory.info.serial_number)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_error)?;
        if let Some(row) = physical {
            let existing_address: String = row.try_get("address").map_err(db_error)?;
            let existing_ref: String = row.try_get("credential_ref").map_err(db_error)?;
            if existing_address != address || existing_ref != credential_ref {
                return Err(Status::already_exists(
                    "device already enrolled with a different registration",
                ));
            }
            return decode(&row);
        }
        if devices >= 256 {
            return Err(Status::resource_exhausted(
                "ONVIF device catalog limit reached",
            ));
        }
        let serial = inventory.info.serial_number.clone();
        let snapshot = snapshot(Uuid::now_v7().to_string(), inventory, 1);
        sqlx::query(
            "INSERT INTO onvif_device
             (device_id, manufacturer, model, serial, address, credential_ref, snapshot)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind(&snapshot.device_id)
        .bind(&snapshot.manufacturer)
        .bind(&snapshot.model)
        .bind(serial)
        .bind(address)
        .bind(credential_ref)
        .bind(snapshot.encode_to_vec())
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
        record_bindings(&mut tx, &snapshot, None).await?;
        tx.commit().await.map_err(db_error)?;
        Ok(snapshot)
    }

    pub async fn enrollment(&self, address: &str) -> Result<Option<Record>, Status> {
        sqlx::query("SELECT snapshot, stale, address, credential_ref, version, serial FROM onvif_device WHERE address = ?")
            .bind(address).fetch_optional(&self.0).await.map_err(db_error)?
            .as_ref().map(record).transpose()
    }

    pub async fn get(&self, device_id: &str) -> Result<Record, Status> {
        Uuid::parse_str(device_id)
            .map_err(|_| Status::invalid_argument("invalid ONVIF device id"))?;
        let row = sqlx::query("SELECT snapshot, stale, address, credential_ref, version, serial FROM onvif_device WHERE device_id = ?")
            .bind(device_id).fetch_optional(&self.0).await.map_err(db_error)?
            .ok_or_else(|| Status::not_found("ONVIF device not enrolled"))?;
        record(&row)
    }

    pub async fn list(&self) -> Result<Vec<Device>, Status> {
        let rows = sqlx::query(
            "SELECT snapshot, stale FROM onvif_device ORDER BY manufacturer, model, device_id",
        )
        .fetch_all(&self.0)
        .await
        .map_err(db_error)?;
        rows.iter()
            .map(|row| {
                let mut summary = decode(row)?;
                summary.channels.clear();
                Ok(summary)
            })
            .collect()
    }

    pub async fn mark_stale(&self, record: &Record) -> Result<(), Status> {
        sqlx::query("UPDATE onvif_device SET stale = 1, version = version + 1 WHERE device_id = ? AND version = ?")
            .bind(&record.snapshot.device_id).bind(record.version)
            .execute(&self.0).await.map_err(db_error)?;
        Ok(())
    }

    pub async fn refresh(
        &self,
        record: &Record,
        address: &str,
        inventory: Inventory,
    ) -> Result<Device, Status> {
        self.refresh_confirmed(record, address, inventory, None)
            .await
    }

    pub async fn refresh_confirmed(
        &self,
        record: &Record,
        address: &str,
        inventory: Inventory,
        confirm: Option<&ProfileRebind>,
    ) -> Result<Device, Status> {
        record.verify_identity(&inventory.info)?;
        let mut tx = self
            .0
            .begin_with("BEGIN IMMEDIATE")
            .await
            .map_err(db_error)?;
        let changed = record.address != address
            || record.snapshot.channels != inventory.channels
            || record.snapshot.media_version != inventory.media_version as i32;
        let revision = record.snapshot.revision + i64::from(changed);
        let snapshot = snapshot(record.snapshot.device_id.clone(), inventory, revision);
        let result = sqlx::query(
            "UPDATE onvif_device SET address = ?, snapshot = ?, stale = 0, version = version + 1
             WHERE device_id = ? AND version = ?",
        )
        .bind(address)
        .bind(snapshot.encode_to_vec())
        .bind(&snapshot.device_id)
        .bind(record.version)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?;
        if result.rows_affected() != 1 {
            return Err(Status::aborted("ONVIF device changed during refresh"));
        }
        record_bindings(&mut tx, &snapshot, confirm).await?;
        tx.commit().await.map_err(db_error)?;
        Ok(snapshot)
    }
}

impl Record {
    pub(crate) fn verify_identity(&self, info: &DeviceInfo) -> Result<(), Status> {
        if self.snapshot.manufacturer != info.manufacturer
            || self.snapshot.model != info.model
            || self.serial != info.serial_number
        {
            return Err(Status::failed_precondition(
                "ONVIF physical device identity has changed",
            ));
        }
        Ok(())
    }
}

fn record(row: &sqlx::sqlite::SqliteRow) -> Result<Record, Status> {
    Ok(Record {
        snapshot: decode(row)?,
        address: row.try_get("address").map_err(db_error)?,
        credential_ref: row.try_get("credential_ref").map_err(db_error)?,
        version: row.try_get("version").map_err(db_error)?,
        serial: row.try_get("serial").map_err(db_error)?,
    })
}

async fn record_bindings(
    tx: &mut Transaction<'_, Sqlite>,
    device: &Device,
    confirm: Option<&ProfileRebind>,
) -> Result<(), Status> {
    let mut confirmed = false;
    for channel in &device.channels {
        for profile in &channel.profiles {
            let previous: Option<String> = sqlx::query_scalar(
                "SELECT channel_id FROM onvif_profile_binding WHERE device_id = ? AND media_version = ? AND profile_id = ?",
            ).bind(&device.device_id).bind(device.media_version).bind(&profile.profile_id)
                .fetch_optional(&mut **tx).await.map_err(db_error)?;
            if let Some(previous) = previous {
                if previous == channel.channel_id {
                    continue;
                }
                if !confirm.is_some_and(|confirm| {
                    confirm.profile_id == profile.profile_id
                        && confirm.previous_channel_id == previous
                        && confirm.new_channel_id == channel.channel_id
                }) {
                    return Err(Status::with_details(
                        tonic::Code::FailedPrecondition,
                        "ONVIF profile changed video source; explicit confirmation is required",
                        ProfileRebind {
                            profile_id: profile.profile_id.clone(),
                            previous_channel_id: previous,
                            new_channel_id: channel.channel_id.clone(),
                        }
                        .encode_to_vec()
                        .into(),
                    ));
                }
                confirmed = true;
            }
            sqlx::query("INSERT INTO onvif_profile_binding (device_id, media_version, profile_id, channel_id) VALUES (?, ?, ?, ?)
                ON CONFLICT (device_id, media_version, profile_id) DO UPDATE SET channel_id = excluded.channel_id")
                .bind(&device.device_id).bind(device.media_version).bind(&profile.profile_id).bind(&channel.channel_id)
                .execute(&mut **tx).await.map_err(db_error)?;
        }
    }
    if confirm.is_some() && !confirmed {
        return Err(Status::failed_precondition(
            "ONVIF profile confirmation does not match the device mapping",
        ));
    }
    Ok(())
}

fn snapshot(device_id: String, inventory: Inventory, revision: i64) -> Device {
    Device {
        device_id,
        manufacturer: inventory.info.manufacturer,
        model: inventory.info.model,
        firmware: inventory.info.firmware_version,
        revision,
        media_version: inventory.media_version as i32,
        channels: inventory.channels,
        verified_at_epoch_ms: now_ms(),
        stale: false,
    }
}

pub(crate) fn now_ms() -> i64 {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    i64::try_from(millis).unwrap_or(i64::MAX)
}

fn decode(row: &sqlx::sqlite::SqliteRow) -> Result<Device, Status> {
    let bytes: Vec<u8> = row.try_get("snapshot").map_err(db_error)?;
    let mut snapshot = Device::decode(bytes.as_slice())
        .map_err(|_| Status::internal("invalid ONVIF catalog snapshot"))?;
    snapshot.stale = row.try_get("stale").map_err(db_error)?;
    Ok(snapshot)
}

fn db_error(error: sqlx::Error) -> Status {
    if matches!(error, sqlx::Error::Database(cause) if cause.is_unique_violation()) {
        return Status::already_exists("ONVIF service address or device already registered");
    }
    base::log::error!("ONVIF SQLite catalog operation failed");
    Status::internal("ONVIF catalog unavailable")
}
