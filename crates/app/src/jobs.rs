//! One worker owns blocking filesystem/Git work. Pending jobs coalesce, and generation IDs
//! prevent cancelled or superseded results from replacing the last successful snapshot.
use crate::model::{Preferences, Snapshot, Source};
use code_explorer_core::{LanguageRegistry, ScanFilters, SizeMetric, scan_directory_with_progress};
use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    time::Instant,
};

#[derive(Debug, Clone, Default)]
pub struct Progress {
    pub stage: String,
    pub detail: String,
    pub files: u64,
    pub lines: u64,
    pub skipped: u64,
    pub fraction: Option<f32>,
}
struct Request {
    id: u64,
    source: Source,
    filters: ScanFilters,
    cancel: Arc<AtomicBool>,
    reclone: bool,
}
enum Command {
    Scan(Request),
    Save(Preferences),
    Retire(Arc<Snapshot>),
}
pub struct Completion {
    pub source: Source,
    pub result: Result<Arc<Snapshot>, String>,
}
struct Reply {
    id: u64,
    completion: Completion,
}
pub struct ActiveJob {
    pub source: Source,
    pub started: Instant,
    cancel: Arc<AtomicBool>,
    id: u64,
}
pub struct Jobs {
    sender: mpsc::Sender<Command>,
    receiver: mpsc::Receiver<Reply>,
    progress: Arc<Mutex<Option<(u64, Progress)>>>,
    pub active: Option<ActiveJob>,
    generation: u64,
}
impl Jobs {
    pub fn new(registry: Arc<LanguageRegistry>) -> Self {
        let (sender, requests) = mpsc::channel();
        let (replies, receiver) = mpsc::channel();
        let progress = Arc::new(Mutex::new(None));
        let worker_progress = progress.clone();
        std::thread::Builder::new()
            .name("code-explorer-indexer".into())
            .spawn(move || {
                while let Ok(command) = requests.recv() {
                    let mut pending = None;
                    let mut preferences = None;
                    match command {
                        Command::Scan(request) => pending = Some(request),
                        Command::Save(p) => preferences = Some(p),
                        Command::Retire(snapshot) => drop(snapshot),
                    }
                    // Keep only the newest request/preferences while the previous scan was running.
                    for command in requests.try_iter() {
                        match command {
                            Command::Scan(request) => pending = Some(request),
                            Command::Save(p) => preferences = Some(p),
                            Command::Retire(snapshot) => drop(snapshot),
                        }
                    }
                    if let Some(p) = preferences
                        && !cfg!(test)
                        && let Err(error) = p.save()
                    {
                        eprintln!("Could not save preferences: {error:#}");
                    }
                    let Some(request) = pending else {
                        continue;
                    };
                    if request.cancel.load(Ordering::Relaxed) {
                        continue;
                    }
                    let update = |value| {
                        if !request.cancel.load(Ordering::Relaxed) {
                            *worker_progress.lock().unwrap_or_else(|e| e.into_inner()) =
                                Some((request.id, value));
                        }
                    };
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        let path = match &request.source {
                            Source::Folder(path) => path.clone(),
                            Source::Repository(url) => {
                                code_explorer_git::clone_public_https_with_progress(
                                    url,
                                    request.reclone,
                                    &request.cancel,
                                    |p| {
                                        update(Progress {
                                            stage: p.stage.clone(),
                                            detail: if p.total > 0 {
                                                format!(
                                                    "{} / {} {}",
                                                    p.completed,
                                                    p.total,
                                                    if p.stage == "Checking out files" {
                                                        "files"
                                                    } else {
                                                        "objects"
                                                    }
                                                )
                                            } else {
                                                url.clone()
                                            },
                                            fraction: (p.total > 0)
                                                .then(|| p.completed as f32 / p.total as f32),
                                            ..Default::default()
                                        });
                                    },
                                )?
                            }
                        };
                        let mut outcome = scan_directory_with_progress(
                            path,
                            &request.filters,
                            SizeMetric::TotalLoc,
                            &registry,
                            &request.cancel,
                            |p| {
                                update(Progress {
                                    stage: if p.assembling {
                                        "Building directory index"
                                    } else {
                                        "Scanning files"
                                    }
                                    .into(),
                                    detail: p.current_path.display().to_string(),
                                    files: p.indexed,
                                    lines: p.total_loc,
                                    skipped: p.skipped,
                                    fraction: None,
                                });
                            },
                        )?;
                        if matches!(request.source, Source::Repository(_)) {
                            outcome.root.name = request.source.name();
                        }
                        Ok::<_, anyhow::Error>(Arc::new(Snapshot::new(outcome)))
                    }))
                    .unwrap_or_else(|_| {
                        Err(anyhow::anyhow!(
                            "The indexing worker encountered an unexpected error. Please retry."
                        ))
                    })
                    .map_err(|error| format!("{error:#}"));
                    if !request.cancel.load(Ordering::Relaxed)
                        && replies
                            .send(Reply {
                                id: request.id,
                                completion: Completion {
                                    source: request.source,
                                    result,
                                },
                            })
                            .is_err()
                    {
                        break;
                    }
                }
            })
            .expect("failed to start indexing worker");
        Self {
            sender,
            receiver,
            progress,
            active: None,
            generation: 0,
        }
    }
    pub fn start(&mut self, source: Source, filters: ScanFilters, reclone: bool) {
        self.cancel();
        self.generation += 1;
        let cancel = Arc::new(AtomicBool::new(false));
        self.active = Some(ActiveJob {
            source: source.clone(),
            started: Instant::now(),
            cancel: cancel.clone(),
            id: self.generation,
        });
        let _ = self.sender.send(Command::Scan(Request {
            id: self.generation,
            source,
            filters,
            cancel,
            reclone,
        }));
    }
    pub fn cancel(&mut self) {
        if let Some(job) = self.active.take() {
            job.cancel.store(true, Ordering::Relaxed);
        }
    }
    pub fn progress(&self) -> Option<Progress> {
        let guard = self.progress.try_lock().ok()?;
        let (id, progress) = guard.as_ref()?;
        self.active
            .as_ref()
            .filter(|job| job.id == *id)
            .map(|_| progress.clone())
    }
    pub fn poll(&mut self) -> Option<Completion> {
        while let Ok(reply) = self.receiver.try_recv() {
            if self.active.as_ref().is_some_and(|job| job.id == reply.id) {
                self.active = None;
                return Some(reply.completion);
            }
            if let Ok(snapshot) = reply.completion.result {
                // Destroying a large discarded tree must not stall a UI frame either.
                let _ = self.sender.send(Command::Retire(snapshot));
            }
        }
        None
    }
    pub fn save(&self, preferences: Preferences) {
        let _ = self.sender.send(Command::Save(preferences));
    }
}
impl Drop for Jobs {
    fn drop(&mut self) {
        self.cancel();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn superseded_and_cancelled_results_cannot_replace_current_data() {
        let mut jobs = Jobs::new(Arc::new(LanguageRegistry::bundled().unwrap()));
        let (sender, receiver) = mpsc::channel();
        jobs.receiver = receiver;
        let make = |id| Reply {
            id,
            completion: Completion {
                source: Source::Folder("/test".into()),
                result: Err("sentinel".into()),
            },
        };
        jobs.active = Some(ActiveJob {
            source: Source::Folder("/test".into()),
            started: Instant::now(),
            cancel: Arc::new(AtomicBool::new(false)),
            id: 2,
        });
        sender.send(make(1)).unwrap();
        assert!(jobs.poll().is_none());
        assert!(jobs.active.is_some());
        sender.send(make(2)).unwrap();
        assert!(jobs.poll().is_some());
        assert!(jobs.active.is_none());
        jobs.active = Some(ActiveJob {
            source: Source::Folder("/test".into()),
            started: Instant::now(),
            cancel: Arc::new(AtomicBool::new(false)),
            id: 3,
        });
        let token = jobs.active.as_ref().unwrap().cancel.clone();
        jobs.cancel();
        assert!(token.load(Ordering::Relaxed));
        sender.send(make(3)).unwrap();
        assert!(jobs.poll().is_none());
    }
}

#[cfg(test)]
mod integration_tests {
    use super::*;
    use std::time::Duration;
    #[test]
    fn worker_scans_only_the_latest_request_and_survives_a_failure() {
        let temp = tempfile::tempdir().unwrap();
        let first = temp.path().join("first");
        let second = temp.path().join("second");
        std::fs::create_dir(&first).unwrap();
        std::fs::create_dir(&second).unwrap();
        std::fs::write(first.join("a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(second.join("b.rs"), "fn b() {}\n").unwrap();
        let mut jobs = Jobs::new(Arc::new(LanguageRegistry::bundled().unwrap()));
        jobs.start(Source::Folder(first), ScanFilters::default(), false);
        jobs.start(
            Source::Folder(second.clone()),
            ScanFilters::default(),
            false,
        );
        loop {
            let reply = jobs.receiver.recv_timeout(Duration::from_secs(5)).unwrap();
            if reply.id != jobs.generation {
                continue;
            }
            let snapshot = reply.completion.result.unwrap();
            assert_eq!(snapshot.root.path, second.canonicalize().unwrap());
            assert_eq!(snapshot.root.totals.files, 1);
            break;
        }
        jobs.start(
            Source::Folder(temp.path().join("missing")),
            ScanFilters::default(),
            false,
        );
        assert!(
            jobs.receiver
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .completion
                .result
                .is_err()
        );
        jobs.start(Source::Folder(second), ScanFilters::default(), false);
        assert!(
            jobs.receiver
                .recv_timeout(Duration::from_secs(5))
                .unwrap()
                .completion
                .result
                .is_ok()
        );
    }
    #[test]
    fn progress_from_a_superseded_generation_is_not_displayed() {
        let mut jobs = Jobs::new(Arc::new(LanguageRegistry::bundled().unwrap()));
        jobs.active = Some(ActiveJob {
            source: Source::Folder("/test".into()),
            started: Instant::now(),
            cancel: Arc::new(AtomicBool::new(false)),
            id: 2,
        });
        *jobs.progress.lock().unwrap() = Some((
            1,
            Progress {
                stage: "old".into(),
                ..Default::default()
            },
        ));
        assert!(jobs.progress().is_none());
        *jobs.progress.lock().unwrap() = Some((
            2,
            Progress {
                stage: "current".into(),
                ..Default::default()
            },
        ));
        assert_eq!(jobs.progress().unwrap().stage, "current");
    }
}
