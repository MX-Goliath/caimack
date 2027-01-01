// SPDX-License-Identifier: AGPL-3.0-only

use super::*;
use crate::storage::MUSIC_DIRECTORY;

#[derive(sqlx::FromRow)]
pub(super) struct Source {
    id: Uuid,
    file_path: String,
    file_size: i64,
    content_hash: String,
    missing_since: Option<DateTime<Utc>>,
}

impl Source {
    pub(super) fn in_library(&self) -> bool {
        Storage::is_library(&self.file_path)
    }
}

pub(super) type Missing = HashMap<String, Source>;

impl LibraryScanner {
    // Use the catalog as the authority, including uploads and imports whose
    // library_files link was never committed. Only keep absent rows in memory.
    pub(super) async fn find_missing(
        &self,
        library: &Walked,
        managed: &Walked,
        cancel: &CancellationToken,
    ) -> anyhow::Result<Missing> {
        let mut missing = Missing::new();
        let mut claimed = vec![false; managed.files.len()];
        let mut after = String::new();
        while !cancel.is_cancelled() {
            let rows = sqlx::query_as::<_, Source>(
                "SELECT id, file_path, file_size, content_hash, missing_since FROM tracks
                 WHERE file_path > $1 AND (file_path LIKE 'library/%' OR file_path LIKE 'music/%')
                 ORDER BY file_path LIMIT $2",
            )
            .bind(&after)
            .bind(SCAN_BATCH)
            .fetch_all(&self.db)
            .await?;
            let Some(last) = rows.last() else { break };
            after.clone_from(&last.file_path);
            for row in rows {
                let Some((folder, path)) = row.file_path.split_once('/') else { continue };
                let uploaded = folder == MUSIC_DIRECTORY;
                let walk = if uploaded { managed } else { library };
                if let Ok(index) = walk.files.binary_search_by(|file| file.path.as_str().cmp(path)) {
                    if uploaded {
                        claimed[index] = true;
                        if row.missing_since.is_some() {
                            self.restore_upload(&row, &walk.files[index]).await?;
                        }
                    }
                } else if walk.could_inspect(path) {
                    missing.insert(row.content_hash.clone(), row);
                }
            }
        }

        // Never import arbitrary files from writable storage. Hash unclaimed
        // candidates only when the size matches a missing recording.
        if !missing.is_empty() {
            let sizes: HashSet<_> = missing.values().map(|source| source.file_size).collect();
            for (file, claimed) in managed.files.iter().zip(claimed) {
                if missing.is_empty() || cancel.is_cancelled() {
                    break;
                }
                if claimed || !sizes.contains(&file.size) || upload_in_progress(&file.path) {
                    continue;
                }
                let target = format!("{MUSIC_DIRECTORY}/{}", file.path);
                match file.inspect(self.storage.resolve(&target)?, |_| Ok(())).await {
                    Ok((hash, ())) => {
                        self.relink(&mut missing, &hash, file, &target).await?;
                    }
                    Err(reason) => self.failed(&target, reason),
                }
            }
        }
        Ok(missing)
    }

    async fn restore_upload(&self, source: &Source, file: &DiskFile) -> anyhow::Result<()> {
        let path = self.storage.resolve(&source.file_path)?;
        match file.inspect(path, |_| Ok(())).await {
            Ok((hash, ())) if hash == source.content_hash => {
                let restored = sqlx::query(
                    "UPDATE tracks SET missing_since=NULL
                     WHERE id=$1 AND file_path=$2 AND content_hash=$3 AND missing_since IS NOT NULL",
                )
                .bind(source.id)
                .bind(&source.file_path)
                .bind(hash)
                .execute(&self.db)
                .await?;
                self.update(|p| p.status.updated += restored.rows_affected());
            }
            Ok(_) => self.failed(&source.file_path, message("The restored file does not match the missing recording.")),
            Err(reason) => self.failed(&source.file_path, reason),
        }
        Ok(())
    }

    pub(super) async fn relink(
        &self,
        missing: &mut Missing,
        hash: &str,
        file: &DiskFile,
        target: &str,
    ) -> anyhow::Result<bool> {
        let Some(source) = missing.get(hash) else { return Ok(false) };
        if !self.absent(&source.file_path).await? {
            return Ok(false);
        }
        let mut tx = self.db.begin().await?;
        let moved = sqlx::query(
            "UPDATE tracks SET file_path=$2, original_file_name=$3, missing_since=NULL
             WHERE id=$1 AND file_path=$4 AND content_hash=$5
               AND NOT EXISTS (SELECT FROM tracks WHERE file_path=$2)",
        )
        .bind(source.id)
        .bind(target)
        .bind(file_name(target))
        .bind(&source.file_path)
        .bind(hash)
        .execute(&mut *tx)
        .await?;
        if moved.rows_affected() == 0 {
            return Ok(false);
        }
        if let Some(old) = source.file_path.strip_prefix("library/") {
            sqlx::query("DELETE FROM library_files WHERE path=$1 AND track_id=$2")
                .bind(old)
                .bind(source.id)
                .execute(&mut *tx)
                .await?;
        }
        if Storage::is_library(target) {
            Self::remember(&mut *tx, file, Some(hash), Some(source.id), Status::Linked, None).await?;
        }
        tx.commit().await?;
        missing.remove(hash);
        self.update(|p| p.status.moved += 1);
        Ok(true)
    }

    async fn absent(&self, relative: &str) -> anyhow::Result<bool> {
        // A copy may have returned since the walk. I/O errors are not deletions.
        let path = self.storage.resolve(relative)?;
        Ok(matches!(tokio::fs::metadata(path).await, Err(e) if e.kind() == std::io::ErrorKind::NotFound))
    }

    pub(super) async fn mark_missing(
        &self,
        missing: Missing,
        library: &Walked,
        managed: &Walked,
        cancel: &CancellationToken,
    ) -> anyhow::Result<()> {
        let now = Utc::now();
        for source in missing.into_values() {
            if cancel.is_cancelled() {
                break;
            }
            let walk = if source.in_library() { library } else { managed };
            // A completely empty mount can be a disconnected drive. Hide the
            // unavailable items but never purge records on this evidence alone.
            let expired = !walk.files.is_empty() && source.missing_since.is_some_and(|at| now - at >= MISSING_GRACE);
            if expired {
                let mut tx = self.db.begin().await?;
                let locked = sqlx::query(
                    "SELECT id FROM tracks WHERE id=$1 AND file_path=$2 AND content_hash=$3 AND missing_since=$4 FOR UPDATE",
                )
                .bind(source.id).bind(&source.file_path).bind(&source.content_hash).bind(source.missing_since)
                .fetch_optional(&mut *tx).await?;
                if locked.is_none() || !self.absent(&source.file_path).await? {
                    continue;
                }
                sqlx::query("DELETE FROM library_files WHERE track_id=$1").bind(source.id).execute(&mut *tx).await?;
                let (_, leftovers) = edit::delete_track_rows(&mut tx, &[source.id]).await?;
                tx.commit().await?;
                leftovers.remove_missing(&self.storage).await;
                self.uploads.hashes.forget(source.id);
                self.update(|p| p.status.removed += 1);
                continue;
            }
            if source.missing_since.is_none() {
                if !self.absent(&source.file_path).await? {
                    continue;
                }
                let hidden = sqlx::query(
                    "UPDATE tracks SET missing_since=$4 WHERE id=$1 AND file_path=$2 AND content_hash=$3 AND missing_since IS NULL",
                )
                .bind(source.id).bind(&source.file_path).bind(&source.content_hash).bind(now)
                .execute(&self.db).await?;
                if hidden.rows_affected() == 0 {
                    continue;
                }
                self.uploads.hashes.forget(source.id);
            }
            self.update(|p| p.status.missing += 1);
        }
        Ok(())
    }
}

// save_track writes to a fresh UUID fan-out path before the database commit.
// Attaching such an unclaimed file can race the uploader's rollback cleanup.
fn upload_in_progress(path: &str) -> bool {
    let Some(stem) = Path::new(path).file_stem().and_then(|s| s.to_str()) else { return false };
    stem.len() == 32
        && stem.bytes().all(|b| b.is_ascii_hexdigit())
        && path.starts_with(&format!("{}/{}/", &stem[30..], &stem[28..30]))
}
