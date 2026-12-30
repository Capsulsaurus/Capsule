//! What an edit of a photo writes in its row, read for every photo and written alone.
//!
//! An edit writes the photo's signed files first and its row after them. This is what the open of a
//! library compares, and puts right when the row was not written.

use capsule_core::sidecar::sidecar_v1::SidecarV1;
use rusqlite::params;
use uuid::Uuid;

use crate::db::{AssetRow, DatabaseDriver};

/// The columns of an `assets` row that an edit can change.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct EditColumns {
    capture_timestamp: i64,
    capture_utc: Option<i64>,
    capture_tz_source: Option<String>,
    stack_id: Option<String>,
    is_stack_hidden: bool,
    rating: i64,
    is_deleted: bool,
    deleted_at: Option<i64>,
    is_hidden: bool,
    caption: Option<String>,
    latitude: Option<f64>,
    longitude: Option<f64>,
    attached_to: Option<String>,
}

impl EditColumns {
    /// These columns as they are to be: those of `row`, which is made from `sidecar` and its history.
    /// What was never written in `sidecar` stays as it is stored, because an app may keep something
    /// there that is nowhere else.
    pub(crate) fn brought_up_to(&self, row: AssetRow, sidecar: &SidecarV1) -> Self {
        let mut now = self.clone();
        (now.is_deleted, now.deleted_at) = (row.is_deleted, row.deleted_at);
        if sidecar.capture_timestamp_user.get().is_some() {
            now.capture_timestamp = row.capture_timestamp;
            now.capture_utc = row.capture_utc;
            now.capture_tz_source = row.capture_tz_source;
        }
        if sidecar.stack_membership.get().is_some() {
            (now.stack_id, now.is_stack_hidden) = (row.stack_id, row.is_stack_hidden);
        }
        if sidecar.rating.get().is_some() {
            now.rating = row.rating;
        }
        if sidecar.hidden.get().is_some() {
            now.is_hidden = row.is_hidden;
        }
        if sidecar.caption.get().is_some() {
            now.caption = row.caption;
        }
        if sidecar.gps_user.get().is_some() {
            (now.latitude, now.longitude) = (row.latitude, row.longitude);
        }
        if sidecar.attached_to.get().is_some() {
            now.attached_to = row.attached_to;
        }
        now
    }
}

impl DatabaseDriver {
    /// Read these columns of every asset that `is_wanted`, and give each to `each`.
    pub(crate) fn read_edit_columns(
        &self,
        is_wanted: impl Fn(&Uuid) -> bool,
        mut each: impl FnMut(Uuid, EditColumns),
    ) -> rusqlite::Result<()> {
        let mut stmt = self.conn.prepare(
            "SELECT uuid, capture_timestamp, capture_utc, capture_tz_source, stack_id,
                    is_stack_hidden, rating, is_deleted, deleted_at, is_hidden, caption,
                    latitude, longitude, attached_to
             FROM assets",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            // An id that is none is not of an asset that Capsule made.
            let id = row.get_ref(0)?.as_str().ok();
            let id = id.and_then(|id| Uuid::parse_str(id).ok());
            let Some(id) = id.filter(&is_wanted) else {
                continue;
            };
            each(
                id,
                EditColumns {
                    capture_timestamp: row.get(1)?,
                    capture_utc: row.get(2)?,
                    capture_tz_source: row.get(3)?,
                    stack_id: row.get(4)?,
                    is_stack_hidden: row.get(5)?,
                    rating: row.get(6)?,
                    is_deleted: row.get(7)?,
                    deleted_at: row.get(8)?,
                    is_hidden: row.get(9)?,
                    caption: row.get(10)?,
                    latitude: row.get(11)?,
                    longitude: row.get(12)?,
                    attached_to: row.get(13)?,
                },
            );
        }
        Ok(())
    }

    /// Write these columns of `asset`, and leave the others.
    pub(crate) fn write_edit_columns(
        &self,
        asset: &Uuid,
        columns: &EditColumns,
    ) -> rusqlite::Result<()> {
        self.conn
            .prepare_cached(
                "UPDATE assets SET capture_timestamp = ?2, capture_utc = ?3, capture_tz_source = ?4,
                    stack_id = ?5, is_stack_hidden = ?6, rating = ?7, is_deleted = ?8,
                    deleted_at = ?9, is_hidden = ?10, caption = ?11, latitude = ?12,
                    longitude = ?13, attached_to = ?14
                 WHERE uuid = ?1",
            )?
            .execute(params![
                asset.to_string(),
                columns.capture_timestamp,
                columns.capture_utc,
                columns.capture_tz_source,
                columns.stack_id,
                columns.is_stack_hidden,
                columns.rating,
                columns.is_deleted,
                columns.deleted_at,
                columns.is_hidden,
                columns.caption,
                columns.latitude,
                columns.longitude,
                columns.attached_to,
            ])?;
        Ok(())
    }
}
