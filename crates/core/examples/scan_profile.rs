//! Run with `cargo run -p code-explorer-core --example scan_profile -- /path/to/repository`.
use code_explorer_core::{LanguageRegistry, ScanFilters, SizeMetric, scan_directory_with_progress};
use std::{sync::atomic::AtomicBool, time::Instant};
fn main() -> anyhow::Result<()> {
    let path = std::env::args_os()
        .nth(1)
        .ok_or_else(|| anyhow::anyhow!("Pass a directory to scan"))?;
    let registry = LanguageRegistry::bundled()?;
    let started = Instant::now();
    let mut reports = 0;
    let outcome = scan_directory_with_progress(
        path,
        &ScanFilters::default(),
        SizeMetric::TotalLoc,
        &registry,
        &AtomicBool::new(false),
        |_| reports += 1,
    )?;
    println!(
        "{} files; {} lines; {} skipped; {:.3}s; {} progress updates",
        outcome.root.totals.files,
        outcome.root.totals.total_loc,
        outcome.progress.skipped,
        started.elapsed().as_secs_f64(),
        reports
    );
    Ok(())
}
