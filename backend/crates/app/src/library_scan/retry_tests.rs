// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;

use super::tests::{folder, tone, uploads};
use super::*;
use crate::catalog::tracks;
use crate::library::settings::AudioQuality;
use crate::streaming;

fn setup(db: &PgPool) -> anyhow::Result<(LibraryScanner, PathBuf, PathBuf)> {
    let root = folder();
    let storage = Storage::open(&root)?;
    let library = root.join("library");
    fs::create_dir(&library)?;
    let scanner = LibraryScanner::new(db.clone(), storage.clone(), uploads(db, &storage));
    Ok((scanner, root, library))
}

#[sqlx::test(migrations = "../../../db/migrations")]
async fn failed_import_retries_without_a_timestamp_change(db: PgPool) -> anyhow::Result<()> {
    let (scanner, root, library) = setup(&db)?;
    let cancel = CancellationToken::new();
    let path = library.join("song.flac");
    let audio = tone(&path, 440, "One")?;
    fs::write(&path, vec![0; audio.len()])?;
    let modified = fs::metadata(&path)?.modified()?;
    scanner.run(&library, &cancel, ScanTrigger::Automatic).await?;
    let (status, retry): (i16, DateTime<Utc>) =
        sqlx::query_as("SELECT status,next_attempt_at FROM library_files").fetch_one(&db).await?;
    assert_eq!(status, Status::Failed as i16);
    assert!(retry > Utc::now());

    fs::write(&path, audio)?;
    fs::File::options().write(true).open(&path)?.set_modified(modified)?;
    scanner.run(&library, &cancel, ScanTrigger::Automatic).await?;
    assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM tracks").fetch_one(&db).await?, 0);
    scanner.run(&library, &cancel, ScanTrigger::Manual).await?;
    let (id, status, cleared): (Uuid, i16, bool) =
        sqlx::query_as("SELECT track_id,status,next_attempt_at IS NULL AND problem IS NULL FROM library_files")
            .fetch_one(&db)
            .await?;
    assert_eq!((status, cleared), (Status::Linked as i16, true));

    // An intentional removal must stay removed even after a manual scan.
    edit::delete_track(&db, &scanner.storage, id).await?;
    scanner.run(&library, &cancel, ScanTrigger::Manual).await?;
    assert_eq!(
        sqlx::query_scalar::<_, i16>("SELECT status FROM library_files").fetch_one(&db).await?,
        Status::Removed as i16
    );
    assert!(path.exists());
    fs::remove_dir_all(root)?;
    Ok(())
}

#[sqlx::test(migrations = "../../../db/migrations")]
async fn changed_audio_refreshes_technical_fields_after_retry_and_preserves_edits(db: PgPool) -> anyhow::Result<()> {
    let (scanner, root, library) = setup(&db)?;
    let cancel = CancellationToken::new();
    let path = library.join("song.flac");
    tone(&path, 440, "One")?;
    scanner.run(&library, &cancel, ScanTrigger::Automatic).await?;
    let id: Uuid = sqlx::query_scalar("UPDATE tracks SET title='Edited',media_cache_hash='old' RETURNING id")
        .fetch_one(&db)
        .await?;
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-nostdin",
            "-loglevel",
            "error",
            "-f",
            "lavfi",
            "-i",
            "sine=frequency=880:duration=3:sample_rate=48000",
            "-y",
        ])
        .arg(&path)
        .status()?;
    anyhow::ensure!(status.success());
    let bytes = fs::read(&path)?;
    fs::write(&path, vec![0; bytes.len()])?;
    let modified = fs::metadata(&path)?.modified()?;
    scanner.run(&library, &cancel, ScanTrigger::Automatic).await?;
    assert!(matches!(streaming::open_track(&db, &scanner.storage, id).await, Err(AppError::NotFound(_))));
    fs::write(&path, &bytes)?;
    fs::File::options().write(true).open(&path)?.set_modified(modified)?;
    sqlx::query("UPDATE library_files SET next_attempt_at=now()").execute(&db).await?;
    scanner.run(&library, &cancel, ScanTrigger::Automatic).await?;

    let dto = tracks::get(&db, Uuid::nil(), id).await?;
    let metadata = media::tags::read(&path).unwrap();
    assert_eq!(dto.title, "Edited");
    assert_eq!(dto.duration_seconds, 3);
    assert_eq!(dto.codec, metadata.codec.map(String::from));
    assert_eq!(dto.sample_rate_hz, Some(48000));
    assert_eq!(dto.bitrate_kbps, metadata.bitrate_kbps);
    assert_eq!(dto.bits_per_sample, metadata.bits_per_sample);
    let (hash, size): (String, i64) = sqlx::query_as(
        "SELECT t.content_hash,t.file_size FROM tracks t JOIN library_files f ON t.id=f.track_id
         WHERE t.id=$1 AND f.status=1 AND f.problem IS NULL AND f.next_attempt_at IS NULL
           AND t.content_hash=f.content_hash AND t.file_size=f.size_bytes AND t.media_cache_hash IS NULL",
    )
    .bind(id)
    .fetch_one(&db)
    .await?;
    assert_eq!((size, hash.clone()), storage::hash_file(&path)?);
    let mut stream = streaming::open_track(&db, &scanner.storage, id).await?;
    assert_eq!(stream.etag, format!("\"{hash}\""));
    let mut received = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut stream.source.file, &mut received).await?;
    assert!(received == bytes);
    fs::remove_dir_all(root)?;
    Ok(())
}

#[sqlx::test(migrations = "../../../db/migrations")]
async fn conflicting_change_blocks_audio_until_the_original_is_restored(db: PgPool) -> anyhow::Result<()> {
    let (scanner, root, library) = setup(&db)?;
    let cancel = CancellationToken::new();
    let a = library.join("a.flac");
    let original = tone(&a, 440, "One")?;
    let other = tone(&library.join("b.flac"), 880, "Two")?;
    scanner.run(&library, &cancel, ScanTrigger::Automatic).await?;
    let (id, hash): (Uuid, String) =
        sqlx::query_as("SELECT id,content_hash FROM tracks WHERE file_path='library/a.flac'").fetch_one(&db).await?;
    let variant = scanner.storage.hls_variant_dir(&hash, AudioQuality::Low)?;
    fs::create_dir_all(&variant)?;
    fs::write(variant.join(media::ffmpeg::HLS_MEDIA), b"cached")?;
    let asset = || {
        streaming::hls_asset(
            &db,
            &scanner.storage,
            &scanner.uploads.hashes,
            id,
            AudioQuality::Low,
            media::ffmpeg::HLS_MEDIA,
            &hash,
        )
    };
    asset().await?;

    fs::write(&a, other)?;
    for trigger in [ScanTrigger::Automatic, ScanTrigger::Manual] {
        scanner.run(&library, &cancel, trigger).await?;
        let (status, old, recorded): (i16, String, String) = sqlx::query_as(
            "SELECT f.status,t.content_hash,f.content_hash FROM tracks t JOIN library_files f ON f.track_id=t.id WHERE t.id=$1",
        ).bind(id).fetch_one(&db).await?;
        assert_eq!(status, Status::Conflict as i16);
        assert_eq!(old, hash);
        assert_eq!(recorded, hash);
        assert!(matches!(streaming::open_track(&db, &scanner.storage, id).await, Err(AppError::NotFound(_))));
        assert!(matches!(asset().await, Err(AppError::NotFound(_))));
    }
    fs::write(&a, &original)?;
    scanner.run(&library, &cancel, ScanTrigger::Automatic).await?;
    let mut stream = streaming::open_track(&db, &scanner.storage, id).await?;
    assert_eq!(stream.etag, format!("\"{hash}\""));
    let mut received = Vec::new();
    tokio::io::AsyncReadExt::read_to_end(&mut stream.source.file, &mut received).await?;
    assert!(received == original);
    fs::remove_dir_all(root)?;
    Ok(())
}

#[sqlx::test(migrations = "../../../db/migrations")]
async fn skipped_copy_is_reconsidered_when_its_duplicate_is_gone(db: PgPool) -> anyhow::Result<()> {
    let (scanner, root, library) = setup(&db)?;
    let cancel = CancellationToken::new();
    let a = library.join("a.flac");
    tone(&a, 440, "One")?;
    fs::copy(&a, library.join("b.flac"))?;
    scanner.run(&library, &cancel, ScanTrigger::Automatic).await?;
    let id: Uuid = sqlx::query_scalar("SELECT id FROM tracks").fetch_one(&db).await?;
    assert_eq!(scanner.status(Lang::En).await.skipped, 1);
    edit::delete_track(&db, &scanner.storage, id).await?;
    scanner.run(&library, &cancel, ScanTrigger::Automatic).await?;
    let path: String = sqlx::query_scalar("SELECT file_path FROM tracks").fetch_one(&db).await?;
    assert_eq!(path, "library/b.flac");
    fs::remove_dir_all(root)?;
    Ok(())
}

#[sqlx::test(migrations = "../../../db/migrations")]
async fn missing_track_leaves_playable_lists_and_returns_with_its_history(db: PgPool) -> anyhow::Result<()> {
    use crate::catalog::overview;
    use crate::library::{favorites, history, playlists};

    let (scanner, root, library) = setup(&db)?;
    let cancel = CancellationToken::new();
    let user = Uuid::now_v7();
    sqlx::query("INSERT INTO users(id,username,password_hash,created_at) VALUES ($1,'listener','unused',now())")
        .bind(user)
        .execute(&db)
        .await?;
    let path = library.join("song.flac");
    let audio = tone(&path, 440, "One")?;
    scanner.run(&library, &cancel, ScanTrigger::Automatic).await?;
    let id: Uuid = sqlx::query_scalar("SELECT id FROM tracks").fetch_one(&db).await?;
    favorites::add(&db, user, id).await?;
    history::record(&db, user, history::RecordPlayRequest { track_id: id, playback_position: 7, listened_seconds: 8 })
        .await?;
    let playlist = playlists::create_with_tracks(
        &db,
        user,
        playlists::PlaylistRequest { name: "Songs".into(), description: None, is_public: false },
        &[id],
    )
    .await?;
    let cache = overview::StatsCache::default();
    let revision = || async { crate::sync::status(&mut *db.acquire().await?, user, None).await };
    let before = revision().await?;
    let stats = || overview::stats(&db, &scanner.storage, &cache, user);
    assert_eq!(stats().await?.track_count, 1);

    // Even the last song must disappear from the playable catalog.
    fs::remove_file(&path)?;
    scanner.run(&library, &cancel, ScanTrigger::Automatic).await?;
    assert_eq!(scanner.status(Lang::En).await.missing, 1);
    let absent = revision().await?;
    assert_ne!(before.catalog_revision, absent.catalog_revision);
    assert!(matches!(tracks::get(&db, user, id).await, Err(AppError::NotFound(_))));
    assert_eq!(favorites::list(&db, user, Default::default()).await?.total, 0);
    assert_eq!(history::recent(&db, user, Default::default()).await?.total, 0);
    assert_eq!(playlists::own(&db, user).await?[0].track_count, 0);
    assert!(playlists::detail(&db, user, playlist.id).await?.tracks.is_empty());
    assert_eq!(stats().await?.track_count, 0);
    assert_eq!(stats().await?.favorite_count, 0);
    let manifest = crate::sync::snapshot(&db, &scanner.storage, user).await?.finish().await?;
    let doc: serde_json::Value = serde_json::from_reader(manifest.file.into_std().await)?;
    for key in ["tracks", "files", "recent"] {
        assert_eq!(doc[key], serde_json::json!([]), "{key}");
    }
    assert_eq!(doc["playlistTracks"], serde_json::json!({}));
    scanner.run(&library, &cancel, ScanTrigger::Automatic).await?;
    assert_eq!(absent.catalog_revision, revision().await?.catalog_revision);

    fs::write(&path, audio)?;
    scanner.run(&library, &cancel, ScanTrigger::Automatic).await?;
    assert_ne!(absent.catalog_revision, revision().await?.catalog_revision);
    assert_eq!(stats().await?.track_count, 1);
    assert!(tracks::get(&db, user, id).await?.is_favorite);
    assert_eq!(history::recent(&db, user, Default::default()).await?.items[0].id, id);
    assert_eq!(playlists::detail(&db, user, playlist.id).await?.tracks[0].id, id);
    streaming::open_track(&db, &scanner.storage, id).await?;
    fs::remove_dir_all(root)?;
    Ok(())
}

#[sqlx::test(migrations = "../../../db/migrations")]
async fn removed_original_promotes_a_previously_skipped_copy_across_roots(db: PgPool) -> anyhow::Result<()> {
    let (scanner, root, library) = setup(&db)?;
    let cancel = CancellationToken::new();
    let copy = library.join("copy.flac");
    let bytes = tone(&copy, 440, "One")?;
    let uploaded = scanner.uploads.upload(Uuid::nil(), "upload.flac", None, &bytes[..], Lang::En).await;
    let id = uploaded.uploaded[0].id;
    let path = || async {
        sqlx::query_scalar::<_, String>("SELECT file_path FROM tracks WHERE id=$1").bind(id).fetch_one(&db).await
    };
    let managed = scanner.storage.resolve(&path().await?)?;
    scanner.run(&library, &cancel, ScanTrigger::Automatic).await?;
    assert_eq!(scanner.status(Lang::En).await.skipped, 1);
    assert!(managed.is_file());
    fs::remove_file(managed)?;
    scanner.run(&library, &cancel, ScanTrigger::Automatic).await?;
    assert_eq!(path().await?, "library/copy.flac");
    let other = library.join("other.flac");
    fs::copy(&copy, &other)?;
    scanner.run(&library, &cancel, ScanTrigger::Automatic).await?;
    fs::remove_file(&copy)?;
    scanner.run(&library, &cancel, ScanTrigger::Automatic).await?;
    assert_eq!(path().await?, "library/other.flac");
    fs::rename(&other, root.join("music/other.flac"))?;
    scanner.run(&library, &cancel, ScanTrigger::Manual).await?;
    assert_eq!(path().await?, "music/other.flac");
    assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM library_files").fetch_one(&db).await?, 0);
    streaming::open_track(&db, &scanner.storage, id).await?;
    fs::remove_dir_all(root)?;
    Ok(())
}

#[sqlx::test(migrations = "../../../db/migrations")]
async fn uploads_reconcile_without_an_external_folder_and_only_recover_identical_audio(
    db: PgPool,
) -> anyhow::Result<()> {
    let (scanner, root, library) = setup(&db)?;
    fs::remove_dir(&library)?;
    let cancel = CancellationToken::new();
    let bytes = tone(&root.join("upload.flac"), 440, "One")?;
    let uploaded = scanner.uploads.upload(Uuid::nil(), "upload.flac", None, &bytes[..], Lang::En).await;
    let id = uploaded.uploaded[0].id;
    let path: String = sqlx::query_scalar("SELECT file_path FROM tracks").fetch_one(&db).await?;
    let renamed = root.join("music/renamed.flac");
    fs::rename(scanner.storage.resolve(&path)?, &renamed)?;
    scanner.run(&library, &cancel, ScanTrigger::Automatic).await?;
    streaming::open_track(&db, &scanner.storage, id).await?;

    fs::remove_file(&renamed)?;
    scanner.run(&library, &cancel, ScanTrigger::Automatic).await?;
    assert!(matches!(tracks::get(&db, Uuid::nil(), id).await, Err(AppError::NotFound(_))));
    fs::write(&renamed, vec![0; bytes.len()])?;
    scanner.run(&library, &cancel, ScanTrigger::Manual).await?;
    assert!(matches!(tracks::get(&db, Uuid::nil(), id).await, Err(AppError::NotFound(_))));
    fs::write(&renamed, &bytes)?;
    scanner.run(&library, &cancel, ScanTrigger::Automatic).await?;
    streaming::open_track(&db, &scanner.storage, id).await?;
    fs::remove_dir_all(root)?;
    Ok(())
}

#[sqlx::test(migrations = "../../../db/migrations")]
async fn empty_mount_never_purges_tracks_and_expiry_rechecks_the_source(db: PgPool) -> anyhow::Result<()> {
    let (scanner, root, library) = setup(&db)?;
    let cancel = CancellationToken::new();
    let path = library.join("old.flac");
    let bytes = tone(&path, 440, "One")?;
    scanner.run(&library, &cancel, ScanTrigger::Automatic).await?;
    fs::remove_file(&path)?;
    scanner.run(&library, &cancel, ScanTrigger::Automatic).await?;
    let id: Uuid = sqlx::query_scalar("UPDATE tracks SET missing_since=now()-interval '31 days' RETURNING id")
        .fetch_one(&db)
        .await?;
    let retained = || async {
        sqlx::query_scalar::<_, bool>("SELECT EXISTS(SELECT FROM tracks WHERE id=$1)").bind(id).fetch_one(&db).await
    };
    scanner.run(&library, &cancel, ScanTrigger::Manual).await?;
    assert!(retained().await?);
    tone(&library.join("new.flac"), 880, "Two")?;
    let walked = walk(&library);
    let managed = walk(&root.join("music"));
    let missing = scanner.find_missing(&walked, &managed, &cancel).await?;
    fs::write(&path, &bytes)?;
    scanner.mark_missing(missing, &walked, &managed, &cancel).await?;
    assert!(retained().await?);
    assert_eq!(fs::read(&path)?, bytes);
    fs::remove_file(&path)?;
    scanner.run(&library, &cancel, ScanTrigger::Automatic).await?;
    assert!(!retained().await?);
    assert_eq!(scanner.status(Lang::En).await.removed, 1);
    fs::remove_dir_all(root)?;
    Ok(())
}

#[cfg(target_os = "linux")]
#[sqlx::test(migrations = "../../../db/migrations")]
async fn filesystem_events_refresh_without_waiting_for_the_interval(db: PgPool) -> anyhow::Result<()> {
    let (scanner, root, library) = setup(&db)?;
    let path = library.join("one.flac");
    tone(&path, 440, "One")?;
    let cancel = CancellationToken::new();
    let worker = scanner.clone().spawn(Some(Duration::from_secs(3600)), cancel.clone());
    let wait = |expected: &'static str| {
        let db = db.clone();
        async move {
            tokio::time::timeout(Duration::from_secs(12), async {
                loop {
                    let path: Option<String> =
                        sqlx::query_scalar("SELECT file_path FROM readable_tracks").fetch_optional(&db).await?;
                    if path.as_deref().unwrap_or_default() == expected {
                        return Ok::<_, sqlx::Error>(());
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
            .await??;
            Ok::<_, anyhow::Error>(())
        }
    };
    scanner.request();
    wait("library/one.flac").await?;
    let moved = root.join("music/two.flac");
    fs::rename(&path, &moved)?;
    wait("music/two.flac").await?;
    fs::remove_file(moved)?;
    wait("").await?;
    cancel.cancel();
    worker.await?;
    fs::remove_dir_all(root)?;
    Ok(())
}

#[sqlx::test(migrations = "../../../db/migrations")]
async fn an_identical_reupload_recovers_a_missing_track_instead_of_reporting_a_duplicate(
    db: PgPool,
) -> anyhow::Result<()> {
    use crate::upload::{ImportDecision, ProbeFile, probe};

    let (scanner, root, library) = setup(&db)?;
    let path = library.join("song.flac");
    let bytes = tone(&path, 440, "One")?;
    let cancel = CancellationToken::new();
    scanner.run(&library, &cancel, ScanTrigger::Automatic).await?;
    let (id, hash): (Uuid, String) = sqlx::query_as("SELECT id, content_hash FROM tracks").fetch_one(&db).await?;
    fs::remove_file(path)?;
    scanner.run(&library, &cancel, ScanTrigger::Automatic).await?;

    let file = ProbeFile {
        file_name: "song.flac".into(),
        content_hash: Some(hash),
        title: Some("Song".into()),
        artist: Some("Band".into()),
        duration_seconds: Some(8),
    };
    let user = Uuid::nil();
    assert_eq!(probe(&db, user, vec![file]).await?.files[0].verdict, ImportDecision::New);
    let result = scanner.uploads.upload(user, "song.flac", None, &bytes[..], Lang::En).await;
    assert_eq!(result.uploaded[0].id, id);
    scanner.run(&library, &cancel, ScanTrigger::Automatic).await?;
    assert_eq!(sqlx::query_scalar::<_, i64>("SELECT count(*) FROM library_files").fetch_one(&db).await?, 0);
    streaming::open_track(&db, &scanner.storage, id).await?;
    fs::remove_dir_all(root)?;
    Ok(())
}
