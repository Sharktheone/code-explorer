use crate::filter::ScanFilters;
use crate::language::LanguageRegistry;
use crate::tree::{CodeTotals, DirectoryNode, FileNode, LanguageBreakdown, SizeMetric};
use anyhow::{Context, Result, bail};
use ignore::WalkBuilder;
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum ScanSource {
    LocalFolder(PathBuf),
    PublicHttpsRepo { url: String, cache_path: PathBuf },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScanRequest {
    pub source: ScanSource,
    pub root_path: PathBuf,
    pub filters: ScanFilters,
    pub metric: SizeMetric,
}

#[derive(Debug, Clone)]
struct FileStat {
    path: PathBuf,
    language: String,
    totals: CodeTotals,
}

#[derive(Debug, Default)]
struct MutableNode {
    totals: CodeTotals,
    languages: HashMap<String, CodeTotals>,
    files: Vec<FileNode>,
}

/// Progress is reported at most ten times per second, plus stage boundaries.
/// Scanning has no known total, so the UI should display counters, not a percentage.
#[derive(Debug, Clone, Default)]
pub struct ScanProgress {
    pub visited: u64,
    pub indexed: u64,
    pub skipped: u64,
    pub total_loc: u64,
    pub current_path: PathBuf,
    pub assembling: bool,
}

#[derive(Debug)]
pub struct ScanOutcome {
    pub root: DirectoryNode,
    pub progress: ScanProgress,
    /// Bounded diagnostics: all skipped files are counted, with the first 100 details retained.
    pub warnings: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
#[error("Operation cancelled")]
pub struct Cancelled;

fn check_cancel(cancel: &AtomicBool) -> Result<()> {
    if cancel.load(Ordering::Relaxed) {
        return Err(Cancelled.into());
    }
    Ok(())
}

pub fn scan_directory(
    root_path: impl AsRef<Path>,
    filters: &ScanFilters,
    metric: SizeMetric,
    registry: &LanguageRegistry,
) -> Result<DirectoryNode> {
    scan_directory_with_progress(
        root_path,
        filters,
        metric,
        registry,
        &AtomicBool::new(false),
        |_| {},
    )
    .map(|outcome| outcome.root)
}

pub fn scan_directory_with_progress(
    root_path: impl AsRef<Path>,
    filters: &ScanFilters,
    metric: SizeMetric,
    registry: &LanguageRegistry,
    cancel: &AtomicBool,
    mut report: impl FnMut(ScanProgress),
) -> Result<ScanOutcome> {
    check_cancel(cancel)?;
    let root_path = root_path
        .as_ref()
        .canonicalize()
        .context("failed to canonicalize scan root")?;
    if !root_path.is_dir() {
        bail!("scan root is not a directory: {}", root_path.display());
    }
    let excluded = filters.exclude_dirs.clone();
    let walk_root = root_path.clone();
    let mut walker = WalkBuilder::new(&root_path);
    walker
        .hidden(!filters.include_hidden)
        .git_ignore(filters.respect_gitignore)
        .git_global(filters.respect_gitignore)
        .git_exclude(filters.respect_gitignore)
        .filter_entry(move |entry| {
            entry.path() == walk_root
                || (entry.file_name() != ".git"
                    && (!entry.file_type().is_some_and(|kind| kind.is_dir())
                        || !excluded.iter().any(|m| m.is_match(entry.path()))))
        });
    if let Some(max_depth) = filters.max_depth {
        walker.max_depth(Some(max_depth));
    }
    let mut file_stats = Vec::new();
    let mut progress = ScanProgress::default();
    let mut warnings = Vec::new();
    let mut last_report = Instant::now();
    report(progress.clone());
    for entry in walker.build() {
        check_cancel(cancel)?;
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                progress.skipped += 1;
                if warnings.len() < 100 {
                    warnings.push(error.to_string());
                }
                continue;
            }
        };
        let path = entry.path();
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        progress.visited += 1;
        progress.current_path = path.strip_prefix(&root_path).unwrap_or(path).to_path_buf();
        if last_report.elapsed() >= Duration::from_millis(100) {
            report(progress.clone());
            last_report = Instant::now();
        }
        // Include directories match the file's parent; ancestors must remain traversable.
        if !filters.allows_dir(path.parent().unwrap_or(&root_path))
            || !filters.allows_extension(path.extension().and_then(|value| value.to_str()))
        {
            continue;
        }
        let language = registry
            .language_for_path(path)
            .unwrap_or_else(|| "Other".to_string());
        if !filters.allows_language(&language) {
            continue;
        }
        match count_file(path) {
            Ok(totals) => {
                progress.indexed += 1;
                progress.total_loc += totals.total_loc;
                file_stats.push(FileStat {
                    path: path.to_path_buf(),
                    language,
                    totals,
                });
            }
            Err(error) => {
                progress.skipped += 1;
                if warnings.len() < 100 {
                    warnings.push(format!("{}: {error}", path.display()));
                }
            }
        }
    }
    check_cancel(cancel)?;
    progress.assembling = true;
    report(progress.clone());
    let root = build_tree(&root_path, file_stats, metric, registry, cancel)?;
    check_cancel(cancel)?;
    Ok(ScanOutcome {
        root,
        progress,
        warnings,
    })
}

fn count_file(path: &Path) -> Result<CodeTotals> {
    let mut totals = CodeTotals {
        files: 1,
        ..CodeTotals::default()
    };

    let config = tokei::Config::default();
    if let Some(language_type) = tokei::LanguageType::from_path(path, &config) {
        match language_type.parse(path.to_path_buf(), &config) {
            Ok(report) => {
                let stats = report.stats.summarise();
                totals.blank_loc = stats.blanks as u64;
                totals.code_loc = stats.code as u64;
                totals.comment_loc = stats.comments as u64;
                totals.total_loc = stats.lines() as u64;
                return Ok(totals);
            }
            Err((error, _)) => return Err(error.into()),
        }
    }

    let content = fs::read_to_string(path)?;
    for line in content.lines() {
        let trimmed = line.trim();
        totals.total_loc += 1;
        if trimmed.is_empty() {
            totals.blank_loc += 1;
        } else if trimmed.starts_with("//")
            || trimmed.starts_with('#')
            || trimmed.starts_with("--")
            || trimmed.starts_with("/*")
            || trimmed.starts_with('*')
        {
            totals.comment_loc += 1;
        } else {
            totals.code_loc += 1;
        }
    }

    Ok(totals)
}

fn build_tree(
    root: &Path,
    files: Vec<FileStat>,
    metric: SizeMetric,
    registry: &LanguageRegistry,
    cancel: &AtomicBool,
) -> Result<DirectoryNode> {
    let mut nodes: BTreeMap<PathBuf, MutableNode> = BTreeMap::new();
    nodes.entry(root.to_path_buf()).or_default();
    for file in files {
        check_cancel(cancel)?;
        let parent = file.path.parent().unwrap_or(root).to_path_buf();
        let mut current = Some(parent.as_path());
        while let Some(dir) = current {
            if !dir.starts_with(root) {
                break;
            }
            let node = nodes.entry(dir.to_path_buf()).or_default();
            node.totals.add_assign(&file.totals);
            node.languages
                .entry(file.language.clone())
                .or_default()
                .add_assign(&file.totals);
            if dir == root {
                break;
            }
            current = dir.parent();
        }
        let name = file
            .path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        nodes
            .get_mut(&parent)
            .expect("parent was inserted")
            .files
            .push(FileNode {
                name,
                color: registry.color_for(&file.language).map(str::to_string),
                path: file.path,
                language: file.language,
                totals: file.totals,
            });
    }
    // Build adjacency once. Materializing each directory must not rescan every file/node.
    let mut children: HashMap<PathBuf, Vec<PathBuf>> = HashMap::new();
    for path in nodes.keys().filter(|path| path.as_path() != root) {
        check_cancel(cancel)?;
        if let Some(parent) = path.parent() {
            children
                .entry(parent.to_path_buf())
                .or_default()
                .push(path.clone());
        }
    }
    materialize_node(
        root,
        root,
        &mut nodes,
        &mut children,
        metric,
        registry,
        cancel,
    )
}

fn materialize_node(
    path: &Path,
    root: &Path,
    nodes: &mut BTreeMap<PathBuf, MutableNode>,
    adjacency: &mut HashMap<PathBuf, Vec<PathBuf>>,
    metric: SizeMetric,
    registry: &LanguageRegistry,
    cancel: &AtomicBool,
) -> Result<DirectoryNode> {
    check_cancel(cancel)?;
    let mutable = nodes.remove(path).unwrap_or_default();
    let languages = language_breakdowns(&mutable.languages, metric, &mutable.totals, registry);
    let mut children = adjacency
        .remove(path)
        .unwrap_or_default()
        .into_iter()
        .map(|child| materialize_node(&child, root, nodes, adjacency, metric, registry, cancel))
        .collect::<Result<Vec<_>>>()?;
    children.sort_by_key(|child| {
        (
            std::cmp::Reverse(metric.value(&child.totals)),
            child.name.clone(),
        )
    });
    let mut files = mutable.files;
    files.sort_by_key(|file| {
        (
            std::cmp::Reverse(metric.value(&file.totals)),
            file.name.clone(),
        )
    });
    let mut node = DirectoryNode::new(path.to_path_buf(), root);
    node.totals = mutable.totals;
    node.prominent_language = languages.first().map(|language| language.language.clone());
    node.languages = languages;
    node.files = files;
    node.children = children;
    Ok(node)
}

fn language_breakdowns(
    languages: &HashMap<String, CodeTotals>,
    metric: SizeMetric,
    directory_totals: &CodeTotals,
    registry: &LanguageRegistry,
) -> Vec<LanguageBreakdown> {
    let total = metric.value(directory_totals).max(1) as f32;
    let mut output: Vec<_> = languages
        .iter()
        .map(|(language, totals)| {
            let value = metric.value(totals) as f32;
            LanguageBreakdown {
                language: language.clone(),
                color: registry.color_for(language).map(str::to_string),
                totals: totals.clone(),
                percent: value / total * 100.0,
            }
        })
        .collect();
    output.sort_by_key(|language| std::cmp::Reverse(metric.value(&language.totals)));
    output
}

pub fn language_summary(
    node: &DirectoryNode,
    metric: SizeMetric,
    small_threshold_percent: f32,
) -> Vec<LanguageBreakdown> {
    let mut summary = Vec::new();
    let mut other = CodeTotals::default();

    let total = metric.value(&node.totals).max(1) as f32;
    let mut languages = node.languages.clone();
    languages.sort_by_key(|language| std::cmp::Reverse(metric.value(&language.totals)));
    for mut language in languages {
        language.percent = metric.value(&language.totals) as f32 / total * 100.0;
        if language.percent < small_threshold_percent {
            other.add_assign(&language.totals);
        } else {
            summary.push(language);
        }
    }

    if metric.value(&other) > 0 {
        let total = metric.value(&node.totals).max(1) as f32;
        summary.push(LanguageBreakdown {
            language: "Other".to_string(),
            color: Some(crate::language::OTHER_LANGUAGE_COLOR.to_string()),
            percent: metric.value(&other) as f32 / total * 100.0,
            totals: other,
        });
    }

    summary
}

pub fn flatten_children_for_list(
    node: &DirectoryNode,
    metric: SizeMetric,
) -> IndexMap<PathBuf, DirectoryNode> {
    let mut children = node.children.clone();
    children.sort_by_key(|child| std::cmp::Reverse(metric.value(&child.totals)));
    children
        .into_iter()
        .map(|child| (child.path.clone(), child))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn scans_nested_directory_totals() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join("src")).unwrap();
        let mut file = fs::File::create(temp.path().join("src/main.rs")).unwrap();
        writeln!(file, "fn main() {{").unwrap();
        writeln!(file, "    println!(\"hi\");").unwrap();
        writeln!(file, "}}").unwrap();

        let registry = LanguageRegistry::bundled().unwrap();
        let root = scan_directory(
            temp.path(),
            &ScanFilters::default(),
            SizeMetric::TotalLoc,
            &registry,
        )
        .unwrap();

        assert_eq!(root.totals.files, 1);
        assert_eq!(root.totals.total_loc, 3);
        assert_eq!(root.languages[0].language, "Rust");
        assert_eq!(root.children[0].name, "src");
    }

    #[test]
    fn skips_unreadable_or_binary_files_without_failing_scan() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("main.rs"), "fn main() {}\n").unwrap();
        fs::write(temp.path().join("blob.bin"), [0, 159, 146, 150]).unwrap();

        let registry = LanguageRegistry::bundled().unwrap();
        let root = scan_directory(
            temp.path(),
            &ScanFilters::default(),
            SizeMetric::TotalLoc,
            &registry,
        )
        .unwrap();

        assert_eq!(root.totals.files, 1);
        assert_eq!(root.languages[0].language, "Rust");
    }
}

#[cfg(test)]
mod regression_tests {
    use super::*;
    use crate::PathMatcher;
    fn scan(path: &Path, filters: &ScanFilters) -> ScanOutcome {
        scan_directory_with_progress(
            path,
            filters,
            SizeMetric::TotalLoc,
            &LanguageRegistry::bundled().unwrap(),
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap()
    }
    #[test]
    fn excluded_directories_are_pruned_before_visiting_files() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir_all(temp.path().join("vendor/deep")).unwrap();
        fs::write(
            temp.path().join("vendor/deep/generated.rs"),
            "fn generated() {}\n",
        )
        .unwrap();
        fs::write(temp.path().join("main.rs"), "fn main() {}\n").unwrap();
        let result = scan(
            temp.path(),
            &ScanFilters {
                exclude_dirs: vec![PathMatcher::new("vendor")],
                ..Default::default()
            },
        );
        assert_eq!(result.root.totals.files, 1);
        assert_eq!(result.progress.visited, 1);
    }
    #[test]
    fn worktree_git_metadata_file_is_never_indexed() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join(".git"), "gitdir: /some/worktree\n").unwrap();
        fs::write(temp.path().join("main.rs"), "fn main() {}\n").unwrap();
        let result = scan(
            temp.path(),
            &ScanFilters {
                include_hidden: true,
                respect_gitignore: false,
                ..Default::default()
            },
        );
        assert_eq!(result.root.totals.files, 1);
        assert_eq!(result.progress.visited, 1);
    }
    #[test]
    fn include_directories_allow_walking_through_ancestors() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir_all(temp.path().join("src/core")).unwrap();
        fs::write(temp.path().join("src/core/lib.rs"), "fn lib() {}\n").unwrap();
        fs::write(temp.path().join("main.rs"), "fn main() {}\n").unwrap();
        assert_eq!(
            scan(
                temp.path(),
                &ScanFilters {
                    include_dirs: vec![PathMatcher::new("src/core")],
                    ..Default::default()
                }
            )
            .root
            .totals
            .files,
            1
        );
    }
    #[test]
    fn hidden_gitignore_and_depth_controls_are_honored() {
        let temp = tempfile::tempdir().unwrap();
        fs::create_dir(temp.path().join(".git")).unwrap();
        fs::write(temp.path().join(".git/config"), "metadata\n").unwrap();
        fs::write(temp.path().join(".gitignore"), "ignored.rs\n").unwrap();
        fs::write(temp.path().join("ignored.rs"), "fn ignored() {}\n").unwrap();
        fs::write(temp.path().join(".hidden.rs"), "fn hidden() {}\n").unwrap();
        fs::write(temp.path().join("main.rs"), "fn main() {}\n").unwrap();
        fs::create_dir(temp.path().join("deep")).unwrap();
        fs::write(temp.path().join("deep/lib.rs"), "fn lib() {}\n").unwrap();
        assert_eq!(
            scan(temp.path(), &ScanFilters::default()).root.totals.files,
            2
        );
        let all = scan(
            temp.path(),
            &ScanFilters {
                include_hidden: true,
                respect_gitignore: false,
                ..Default::default()
            },
        );
        assert_eq!(all.root.totals.files, 5);
        assert!(all.root.children.iter().all(|node| node.name != ".git"));
        assert_eq!(
            scan(
                temp.path(),
                &ScanFilters {
                    max_depth: Some(1),
                    ..Default::default()
                }
            )
            .root
            .totals
            .files,
            1
        );
    }
    #[test]
    fn cancellation_works_before_scan_and_at_assembly_boundary() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("main.rs"), "fn main() {}\n").unwrap();
        let registry = LanguageRegistry::bundled().unwrap();
        let cancel = AtomicBool::new(true);
        let result = scan_directory_with_progress(
            temp.path(),
            &ScanFilters::default(),
            SizeMetric::TotalLoc,
            &registry,
            &cancel,
            |_| {},
        );
        assert!(result.unwrap_err().is::<Cancelled>());
        cancel.store(false, Ordering::Relaxed);
        let result = scan_directory_with_progress(
            temp.path(),
            &ScanFilters::default(),
            SizeMetric::TotalLoc,
            &registry,
            &cancel,
            |p| {
                if p.assembling {
                    cancel.store(true, Ordering::Relaxed);
                }
            },
        );
        assert!(result.unwrap_err().is::<Cancelled>());
    }
    #[test]
    fn progress_and_skipped_diagnostics_describe_the_completed_scan() {
        let temp = tempfile::tempdir().unwrap();
        fs::write(temp.path().join("main.rs"), "// comment\nfn main() {}\n\n").unwrap();
        for i in 0..110 {
            fs::write(temp.path().join(format!("{i}.bin")), [0xff, 0xfe]).unwrap();
        }
        let mut reports = Vec::new();
        let result = scan_directory_with_progress(
            temp.path(),
            &ScanFilters::default(),
            SizeMetric::TotalLoc,
            &LanguageRegistry::bundled().unwrap(),
            &AtomicBool::new(false),
            |p| reports.push(p),
        )
        .unwrap();
        assert_eq!(result.progress.indexed, 1);
        assert_eq!(result.progress.skipped, 110);
        assert_eq!(result.warnings.len(), 100);
        assert_eq!(result.root.totals.total_loc, 3);
        assert!(reports.last().unwrap().assembling);
        assert_eq!(reports.last().unwrap().indexed, result.root.totals.files);
    }
    #[test]
    fn wide_nested_tree_preserves_all_totals() {
        let temp = tempfile::tempdir().unwrap();
        for i in 0..160 {
            let dir = temp.path().join(format!("dir{i}/src"));
            fs::create_dir_all(&dir).unwrap();
            for j in 0..8 {
                fs::write(dir.join(format!("file{j}.rs")), "fn lib() {}\n").unwrap();
            }
        }
        let result = scan(temp.path(), &ScanFilters::default());
        assert_eq!(result.root.totals.files, 1280);
        assert_eq!(result.root.totals.code_loc, 1280);
        assert_eq!(result.root.children.len(), 160);
        assert!(
            result
                .root
                .children
                .iter()
                .all(|child| child.totals.files == 8)
        );
    }
}
