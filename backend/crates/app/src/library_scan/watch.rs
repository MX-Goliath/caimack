// SPDX-License-Identifier: AGPL-3.0-only

use super::*;
use notify::{Config, Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

pub(super) const QUIET: Duration = Duration::from_secs(2);

// The notification is just a hint. Reconcile both trees together after a
// burst so that a rename is handled even if the OS reported remove + create.
pub(super) fn start(storage: &Storage, changed: Arc<Notify>) -> anyhow::Result<RecommendedWatcher> {
    let events = move |result: notify::Result<Event>| match result {
        Ok(event) if event.need_rescan() || !matches!(event.kind, EventKind::Access(_)) => changed.notify_one(),
        Ok(_) => {}
        Err(error) => tracing::warn!(%error, "Music folder notification failed; scheduled scans remain active"),
    };
    let mut watcher = RecommendedWatcher::new(events, Config::default().with_follow_symlinks(false))?;
    for root in [storage.library_path(), storage.resolve(storage::MUSIC_DIRECTORY)?] {
        // The configured library itself is often a symlink.
        if root.is_dir()
            && let Err(error) = watcher.watch(&root.canonicalize()?, RecursiveMode::Recursive)
        {
            tracing::warn!(%error, folder = %root.display(), "Cannot watch music folder; scheduled scans remain active");
        }
    }
    Ok(watcher)
}
