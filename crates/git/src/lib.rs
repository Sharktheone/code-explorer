use anyhow::{Context, Result, bail};
use git2::{
    FetchOptions, RemoteCallbacks, Repository,
    build::{CheckoutBuilder, RepoBuilder},
};
use sha2::{Digest, Sha256};
use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

#[derive(Debug, Clone, Default)]
pub struct CloneProgress {
    pub stage: String,
    pub completed: usize,
    pub total: usize,
}

pub fn cache_path_for_url(url: &str) -> Result<PathBuf> {
    let parsed = url::Url::parse(url).context("Enter a valid public HTTPS repository URL")?;
    if parsed.scheme() != "https"
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        bail!("Only public HTTPS repository URLs without embedded credentials are supported");
    }
    let mut hasher = Sha256::new();
    hasher.update(url.as_bytes());
    let hash = format!("{:x}", hasher.finalize());
    let base = dirs::cache_dir()
        .context("failed to locate user cache directory")?
        .join("code-explorer")
        .join("repos");
    Ok(base.join(hash))
}

pub fn clone_public_https(url: &str, reclone: bool) -> Result<PathBuf> {
    clone_public_https_with_progress(url, reclone, &AtomicBool::new(false), |_| {})
}

pub fn clone_public_https_with_progress(
    url: &str,
    reclone: bool,
    cancel: &AtomicBool,
    report: impl FnMut(CloneProgress),
) -> Result<PathBuf> {
    let path = cache_path_for_url(url)?;
    clone_into_cache(url, &path, reclone, cancel, report)
}

fn clone_into_cache(
    source: &str,
    path: &Path,
    reclone: bool,
    cancel: &AtomicBool,
    mut report: impl FnMut(CloneProgress),
) -> Result<PathBuf> {
    if cancel.load(Ordering::Relaxed) {
        bail!("Operation cancelled");
    }
    if path.exists() && !reclone && Repository::open(path).is_ok() {
        report(CloneProgress {
            stage: "Opening cached repository".into(),
            ..Default::default()
        });
        return Ok(path.to_path_buf());
    }
    let parent = path.parent().context("cache has no parent")?;
    std::fs::create_dir_all(parent).context("failed to create clone cache directory")?;
    // A failed or cancelled clone never becomes a cache hit, and recloning preserves the old cache.
    let staging = tempfile::Builder::new()
        .prefix(".clone-")
        .tempdir_in(parent)?;
    let destination = staging.path().join("repository");
    report(CloneProgress {
        stage: "Connecting to repository".into(),
        ..Default::default()
    });
    {
        let report = std::cell::RefCell::new(&mut report);
        let mut callbacks = RemoteCallbacks::new();
        let mut last_report = Instant::now() - Duration::from_secs(1);
        callbacks.transfer_progress(|stats| {
            if cancel.load(Ordering::Relaxed) {
                return false;
            }
            if last_report.elapsed() >= Duration::from_millis(100)
                || stats.received_objects() == stats.total_objects()
            {
                (report.borrow_mut())(CloneProgress {
                    stage: "Receiving objects".into(),
                    completed: stats.received_objects(),
                    total: stats.total_objects(),
                });
                last_report = Instant::now();
            }
            true
        });
        let mut fetch = FetchOptions::new();
        fetch.remote_callbacks(callbacks);
        let mut checkout = CheckoutBuilder::new();
        checkout.notify_on(git2::CheckoutNotificationType::all());
        checkout.notify(|_, _, _, _, _| !cancel.load(Ordering::Relaxed));
        let mut last_checkout = Instant::now() - Duration::from_secs(1);
        checkout.progress(|_, completed, total| {
            if last_checkout.elapsed() >= Duration::from_millis(100) || completed == total {
                (report.borrow_mut())(CloneProgress {
                    stage: "Checking out files".into(),
                    completed,
                    total,
                });
                last_checkout = Instant::now();
            }
        });
        RepoBuilder::new()
            .fetch_options(fetch)
            .with_checkout(checkout)
            .clone(source, &destination)
            .with_context(|| format!("failed to clone {source}"))?;
    }
    if cancel.load(Ordering::Relaxed) {
        bail!("Operation cancelled");
    }
    let backup = staging.path().join("previous");
    if path.exists() {
        std::fs::rename(path, &backup).context("failed to preserve previous cache")?;
    }
    if let Err(error) = std::fs::rename(&destination, path) {
        if backup.exists()
            && let Err(restore_error) = std::fs::rename(&backup, path)
        {
            // Never let temporary-directory cleanup delete the only remaining cache.
            let preserved = staging.keep().join("previous");
            bail!(
                "failed to install clone ({error}) or restore cache ({restore_error}); previous cache preserved at {}",
                preserved.display()
            );
        }
        return Err(error).context("failed to install cloned repository");
    }
    Ok(path.to_path_buf())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_urls_and_uses_stable_distinct_cache_paths() {
        for url in [
            "http://example.com/a",
            "ssh://git@example.com/a",
            "https://user:secret@example.com/a",
            "https://",
        ] {
            assert!(cache_path_for_url(url).is_err());
        }
        let a = cache_path_for_url("https://example.com/a").unwrap();
        assert_eq!(a, cache_path_for_url("https://example.com/a").unwrap());
        assert_ne!(a, cache_path_for_url("https://example.com/b").unwrap());
    }
    #[test]
    fn cancellation_and_failed_reclone_leave_valid_cache_untouched() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        Repository::init(&source).unwrap();
        let cache = temp.path().join("cache");
        clone_into_cache(
            source.to_str().unwrap(),
            &cache,
            false,
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        assert!(Repository::open(&cache).is_ok());
        assert!(
            clone_into_cache("missing", &cache, true, &AtomicBool::new(false), |_| {}).is_err()
        );
        assert!(Repository::open(&cache).is_ok());
        assert!(
            clone_into_cache(
                source.to_str().unwrap(),
                &cache,
                true,
                &AtomicBool::new(true),
                |_| {}
            )
            .is_err()
        );
        assert!(Repository::open(&cache).is_ok());
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 2);
    }
    #[test]
    fn failed_clone_is_not_cached() {
        let temp = tempfile::tempdir().unwrap();
        let cache = temp.path().join("cache");
        assert!(
            clone_into_cache("missing", &cache, false, &AtomicBool::new(false), |_| {}).is_err()
        );
        assert!(!cache.exists());
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
    }
}

#[cfg(test)]
mod progress_tests {
    use super::*;
    #[test]
    fn cancelling_during_checkout_discards_the_staging_repository() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source");
        let repo = Repository::init(&source).unwrap();
        std::fs::write(source.join("main.rs"), "fn main() {}\n").unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(Path::new("main.rs")).unwrap();
        index.write().unwrap();
        let oid = index.write_tree().unwrap();
        let tree = repo.find_tree(oid).unwrap();
        let signature = git2::Signature::now("Test", "test@example.invalid").unwrap();
        repo.commit(Some("HEAD"), &signature, &signature, "fixture", &tree, &[])
            .unwrap();
        let cache = temp.path().join("cache");
        let cancel = AtomicBool::new(false);
        let mut checkout_reported = false;
        let result = clone_into_cache(
            source.to_str().unwrap(),
            &cache,
            false,
            &cancel,
            |progress| {
                if progress.stage == "Checking out files" {
                    checkout_reported = true;
                    cancel.store(true, Ordering::Relaxed);
                }
            },
        );
        assert!(checkout_reported);
        assert!(result.is_err());
        assert!(!cache.exists());
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
    }
}
