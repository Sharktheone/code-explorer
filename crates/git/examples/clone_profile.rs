//! Manually exercise HTTPS cloning and its progress callbacks against a public repository.
use code_explorer_git::clone_public_https_with_progress;
use std::{sync::atomic::AtomicBool, time::Instant};
fn main() -> anyhow::Result<()> {
    let url = std::env::args()
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("Pass a public HTTPS Git URL"))?;
    let started = Instant::now();
    let path =
        clone_public_https_with_progress(&url, false, &AtomicBool::new(false), |progress| {
            eprintln!(
                "{}: {} / {}",
                progress.stage, progress.completed, progress.total
            );
        })?;
    println!(
        "{} ({:.3}s)",
        path.display(),
        started.elapsed().as_secs_f64()
    );
    Ok(())
}
