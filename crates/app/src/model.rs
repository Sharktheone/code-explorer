use code_explorer_core::{
    CodeTotals, DirectoryNode, LanguageBreakdown, PathMatcher, ScanFilters, ScanOutcome,
    SizeMetric,
    scan::language_summary,
    treemap::{self, TreemapRect},
    visualization::{AttentionLevel, attention_for},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum Source {
    Folder(PathBuf),
    Repository(String),
}
impl Source {
    pub fn label(&self) -> String {
        match self {
            Self::Folder(path) => path.display().to_string(),
            Self::Repository(url) => url.clone(),
        }
    }
    pub fn name(&self) -> String {
        match self {
            Self::Folder(path) => path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string()),
            Self::Repository(url) => url
                .split(['?', '#'])
                .next()
                .unwrap_or(url)
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or("repository")
                .trim_end_matches(".git")
                .to_string(),
        }
    }
    pub fn parse(value: &str) -> anyhow::Result<Self> {
        let value = value.trim();
        anyhow::ensure!(
            !value.is_empty(),
            "Enter a folder path or public HTTPS repository URL"
        );
        if value.contains("://") || value.starts_with("git@") {
            code_explorer_git::cache_path_for_url(value)?;
            Ok(Self::Repository(value.into()))
        } else {
            let path = if value == "~" || value.starts_with("~/") {
                dirs::home_dir()
                    .ok_or_else(|| anyhow::anyhow!("Home directory unavailable"))?
                    .join(value.strip_prefix("~/").unwrap_or(""))
            } else {
                PathBuf::from(value)
            };
            Ok(Self::Folder(path))
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct FilterDraft {
    pub include_extensions: String,
    pub exclude_extensions: String,
    pub include_languages: String,
    pub exclude_languages: String,
    pub exclude_dirs: String,
    pub max_depth: String,
    pub include_hidden: bool,
    pub ignore_disabled: bool,
}
impl FilterDraft {
    pub fn parse(&self) -> anyhow::Result<ScanFilters> {
        let max_depth = if self.max_depth.trim().is_empty() {
            None
        } else {
            Some(self.max_depth.trim().parse::<usize>().map_err(|_| {
                anyhow::anyhow!("Maximum depth must be a non-negative whole number")
            })?)
        };
        Ok(ScanFilters {
            include_extensions: split(&self.include_extensions, true),
            exclude_extensions: split(&self.exclude_extensions, true),
            include_languages: split(&self.include_languages, false),
            exclude_languages: split(&self.exclude_languages, false),
            exclude_dirs: split(&self.exclude_dirs, false)
                .into_iter()
                .map(PathMatcher::new)
                .collect(),
            respect_gitignore: !self.ignore_disabled,
            include_hidden: self.include_hidden,
            max_depth,
            ..Default::default()
        })
    }
    pub fn count(&self) -> usize {
        [
            &self.include_extensions,
            &self.exclude_extensions,
            &self.include_languages,
            &self.exclude_languages,
            &self.exclude_dirs,
            &self.max_depth,
        ]
        .iter()
        .filter(|v| !v.trim().is_empty())
        .count()
            + usize::from(self.include_hidden)
            + usize::from(self.ignore_disabled)
    }
}
fn split(value: &str, extensions: bool) -> Vec<String> {
    value
        .split(|ch| ch == ',' || ch == ';' || (extensions && ch == ' '))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .collect()
}
pub fn append_filter(current: &str, value: &str) -> String {
    let mut values = split(current, false);
    if !values.iter().any(|v| v.eq_ignore_ascii_case(value)) {
        values.push(value.into());
    }
    values.join(", ")
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub recent: Vec<Source>,
    pub filters: FilterDraft,
    pub metric: SizeMetric,
    pub row_bars: bool,
    pub tile_limit: usize,
    pub dark: bool,
}
impl Default for Preferences {
    fn default() -> Self {
        Self {
            recent: Vec::new(),
            filters: FilterDraft::default(),
            metric: SizeMetric::TotalLoc,
            row_bars: false,
            tile_limit: 24,
            dark: true,
        }
    }
}
impl Preferences {
    pub fn path() -> Option<PathBuf> {
        dirs::config_dir().map(|p| p.join("code-explorer/preferences.json"))
    }
    pub fn load() -> Self {
        Self::path()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default()
    }
    pub fn remember(&mut self, source: Source) {
        self.recent.retain(|entry| entry != &source);
        self.recent.insert(0, source);
        self.recent.truncate(8);
    }
    pub fn save(&self) -> anyhow::Result<()> {
        if let Some(path) = Self::path() {
            std::fs::create_dir_all(path.parent().unwrap())?;
            let temp = path.with_extension("json.tmp");
            std::fs::write(&temp, serde_json::to_vec_pretty(self)?)?;
            std::fs::rename(temp, path)?;
        }
        Ok(())
    }
}

#[derive(Debug)]
enum Location {
    Directory(Vec<usize>),
    File(Vec<usize>, usize),
}
#[derive(Debug)]
pub struct Snapshot {
    pub root: DirectoryNode,
    index: HashMap<PathBuf, Location>,
    search: Vec<(PathBuf, String)>,
    pub skipped: u64,
    pub warnings: Vec<String>,
    pub visited: u64,
}
impl Snapshot {
    pub fn new(outcome: ScanOutcome) -> Self {
        fn walk(
            node: &DirectoryNode,
            route: &mut Vec<usize>,
            index: &mut HashMap<PathBuf, Location>,
        ) {
            index.insert(node.path.clone(), Location::Directory(route.clone()));
            for (i, file) in node.files.iter().enumerate() {
                index.insert(file.path.clone(), Location::File(route.clone(), i));
            }
            for (i, child) in node.children.iter().enumerate() {
                route.push(i);
                walk(child, route, index);
                route.pop();
            }
        }
        let mut index = HashMap::new();
        walk(&outcome.root, &mut Vec::new(), &mut index);
        let mut search: Vec<_> = index
            .keys()
            .map(|path| {
                (
                    path.clone(),
                    path.strip_prefix(&outcome.root.path)
                        .unwrap_or(path)
                        .to_string_lossy()
                        .to_lowercase(),
                )
            })
            .collect();
        search.sort_by(|a, b| a.0.cmp(&b.0));
        Self {
            root: outcome.root,
            index,
            search,
            skipped: outcome.progress.skipped,
            visited: outcome.progress.visited,
            warnings: outcome.warnings,
        }
    }
    fn route(&self, route: &[usize]) -> &DirectoryNode {
        route.iter().fold(&self.root, |node, &i| &node.children[i])
    }
    pub fn directory(&self, path: &Path) -> Option<&DirectoryNode> {
        match self.index.get(path) {
            Some(Location::Directory(route)) => Some(self.route(route)),
            _ => None,
        }
    }
    pub fn row(&self, path: &Path, metric: SizeMetric, total: u64) -> Option<Row> {
        match self.index.get(path)? {
            Location::Directory(route) => {
                Some(Row::directory(self.route(route), metric, total, 1.0, false))
            }
            Location::File(route, i) => {
                Some(Row::file(&self.route(route).files[*i], metric, total))
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct Row {
    pub path: PathBuf,
    pub name: String,
    pub directory: bool,
    pub totals: CodeTotals,
    pub language: String,
    pub color: String,
    pub percent: f32,
    pub attention: AttentionLevel,
    pub bars: Vec<LanguageBreakdown>,
    pub tooltip: String,
}
impl Row {
    fn directory(
        node: &DirectoryNode,
        metric: SizeMetric,
        total: u64,
        rank: f32,
        collapse: bool,
    ) -> Self {
        let mut node = node;
        let mut name = node.name.clone();
        while collapse
            && node.files.is_empty()
            && node.children.len() == 1
            && node.totals == node.children[0].totals
        {
            node = &node.children[0];
            name.push('/');
            name.push_str(&node.name);
        }
        let bars = language_summary(node, metric, 2.0);
        let language = bars
            .first()
            .map(|l| l.language.clone())
            .unwrap_or_else(|| "Other".into());
        let color = bars
            .first()
            .and_then(|l| l.color.clone())
            .unwrap_or_else(|| "#8b949e".into());
        let mut row = Self {
            path: node.path.clone(),
            name,
            directory: true,
            totals: node.totals.clone(),
            language,
            color,
            percent: metric.value(&node.totals) as f32 / total.max(1) as f32 * 100.0,
            attention: attention_for(&node.path, rank, metric.value(&node.totals)),
            bars,
            tooltip: String::new(),
        };
        row.tooltip = row.details();
        row
    }
    fn file(file: &code_explorer_core::FileNode, metric: SizeMetric, total: u64) -> Self {
        let mut row = Self {
            path: file.path.clone(),
            name: file.name.clone(),
            directory: false,
            totals: file.totals.clone(),
            language: file.language.clone(),
            color: file.color.clone().unwrap_or_else(|| "#8b949e".into()),
            percent: metric.value(&file.totals) as f32 / total.max(1) as f32 * 100.0,
            attention: AttentionLevel::Small,
            bars: vec![LanguageBreakdown {
                language: file.language.clone(),
                color: file.color.clone(),
                totals: file.totals.clone(),
                percent: 100.0,
            }],
            tooltip: String::new(),
        };
        row.tooltip = row.details();
        row
    }
    fn details(&self) -> String {
        format!(
            "{}\n{} · {} files\n{} total lines · {} code · {} comments · {} blank",
            self.path.display(),
            self.language,
            number(self.totals.files),
            number(self.totals.total_loc),
            number(self.totals.code_loc),
            number(self.totals.comment_loc),
            number(self.totals.blank_loc)
        )
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Sort {
    #[default]
    Size,
    Name,
    Files,
}
#[derive(Debug)]
pub struct ViewData {
    pub metric: SizeMetric,
    pub path: PathBuf,
    pub name: String,
    pub totals: CodeTotals,
    pub rows: Vec<Row>,
    pub languages: Vec<LanguageBreakdown>,
    pub tiles: Vec<TreemapRect>,
    pub crumbs: Vec<(String, PathBuf)>,
    pub search_count: usize,
    pub searching: bool,
}
impl ViewData {
    pub fn prepare(
        snapshot: Arc<Snapshot>,
        path: PathBuf,
        metric: SizeMetric,
        limit: usize,
        query: String,
        sort: Sort,
    ) -> Self {
        let node = snapshot.directory(&path).unwrap_or(&snapshot.root);
        let searching = !query.trim().is_empty();
        let total = metric.value(&node.totals);
        let mut search_count = 0;
        let mut rows = if searching {
            let query = query.trim().to_lowercase();
            snapshot
                .search
                .iter()
                .filter(|(_, text)| text.contains(&query))
                .filter_map(|(path, _)| {
                    search_count += 1;
                    if search_count > 500 {
                        return None;
                    }
                    let mut row =
                        snapshot.row(path, metric, metric.value(&snapshot.root.totals))?;
                    row.name = path
                        .strip_prefix(&snapshot.root.path)
                        .unwrap_or(path)
                        .display()
                        .to_string();
                    Some(row)
                })
                .collect::<Vec<_>>()
        } else {
            let mut children: Vec<_> = node.children.iter().collect();
            children.sort_by_key(|child| std::cmp::Reverse(metric.value(&child.totals)));
            let count = children.len().max(1) as f32;
            children
                .into_iter()
                .enumerate()
                .map(|(i, child)| Row::directory(child, metric, total, i as f32 / count, true))
                .chain(node.files.iter().map(|file| Row::file(file, metric, total)))
                .collect::<Vec<_>>()
        };
        rows.sort_by(|a, b| match sort {
            Sort::Size => metric
                .value(&b.totals)
                .cmp(&metric.value(&a.totals))
                .then_with(|| a.path.cmp(&b.path)),
            Sort::Name => a.name.to_lowercase().cmp(&b.name.to_lowercase()),
            Sort::Files => b
                .totals
                .files
                .cmp(&a.totals.files)
                .then_with(|| a.path.cmp(&b.path)),
        });
        let mut crumbs = vec![(snapshot.root.name.clone(), snapshot.root.path.clone())];
        if let Ok(relative) = node.path.strip_prefix(&snapshot.root.path) {
            let mut path = snapshot.root.path.clone();
            for part in relative.components() {
                path.push(part);
                crumbs.push((
                    part.as_os_str().to_string_lossy().into_owned(),
                    path.clone(),
                ));
            }
        }
        Self {
            metric,
            path: node.path.clone(),
            name: node.name.clone(),
            totals: node.totals.clone(),
            rows,
            languages: language_summary(node, metric, 2.0),
            tiles: treemap::layout_children(node, metric, limit, "#46536b"),
            crumbs,
            search_count,
            searching,
        }
    }
    pub fn summary_csv(&self, metric: SizeMetric) -> String {
        let mut csv = format!(
            "path,kind,{},files,code,comments,blank,share_percent\n",
            metric.label()
        );
        for row in &self.rows {
            csv.push_str(&format!(
                "\"{}\",{},{},{},{},{},{},{:.2}\n",
                row.path.display().to_string().replace('"', "\"\""),
                if row.directory { "directory" } else { "file" },
                metric.value(&row.totals),
                row.totals.files,
                row.totals.code_loc,
                row.totals.comment_loc,
                row.totals.blank_loc,
                row.percent
            ));
        }
        csv
    }
}
pub fn number(value: u64) -> String {
    let text = value.to_string();
    text.chars()
        .enumerate()
        .fold(String::new(), |mut out, (i, ch)| {
            if i > 0 && (text.len() - i).is_multiple_of(3) {
                out.push(',');
            }
            out.push(ch);
            out
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use code_explorer_core::{LanguageRegistry, scan_directory_with_progress};
    use std::sync::atomic::AtomicBool;

    fn fixture() -> (tempfile::TempDir, Arc<Snapshot>) {
        let temp = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(temp.path().join("src/nested")).unwrap();
        std::fs::write(
            temp.path().join("src/nested/main.rs"),
            "// comment\nfn main() {}\n\n",
        )
        .unwrap();
        std::fs::write(temp.path().join("README.md"), "hello\nworld\n").unwrap();
        let outcome = scan_directory_with_progress(
            temp.path(),
            &ScanFilters::default(),
            SizeMetric::TotalLoc,
            &LanguageRegistry::bundled().unwrap(),
            &AtomicBool::new(false),
            |_| {},
        )
        .unwrap();
        (temp, Arc::new(Snapshot::new(outcome)))
    }
    #[test]
    fn source_input_supports_paths_home_and_validated_https_only() {
        assert!(Source::parse("").is_err());
        assert!(matches!(Source::parse(" . ").unwrap(), Source::Folder(_)));
        assert!(
            matches!(Source::parse("~/code").unwrap(), Source::Folder(path) if path.is_absolute())
        );
        assert!(matches!(
            Source::parse("https://github.com/a/b").unwrap(),
            Source::Repository(_)
        ));
        assert_eq!(
            Source::parse("https://github.com/a/my-repo.git")
                .unwrap()
                .name(),
            "my-repo"
        );
        assert!(Source::parse("git@github.com:a/b").is_err());
        assert!(Source::parse("https://token@github.com/a/b").is_err());
    }
    #[test]
    fn filters_preserve_language_names_and_reject_invalid_depth() {
        let draft = FilterDraft {
            include_extensions: "rs ts;py".into(),
            include_languages: "C++, Visual Basic .NET".into(),
            max_depth: "4".into(),
            ..Default::default()
        };
        let filters = draft.parse().unwrap();
        assert_eq!(filters.include_extensions, ["rs", "ts", "py"]);
        assert_eq!(filters.include_languages, ["C++", "Visual Basic .NET"]);
        assert_eq!(filters.max_depth, Some(4));
        assert!(
            FilterDraft {
                max_depth: "-1".into(),
                ..Default::default()
            }
            .parse()
            .is_err()
        );
        assert!(
            FilterDraft {
                max_depth: "abc".into(),
                ..Default::default()
            }
            .parse()
            .is_err()
        );
        assert_eq!(append_filter("Rust", "rust"), "Rust");
    }
    #[test]
    fn navigation_collapses_chains_and_breadcrumbs_jump_to_real_paths() {
        let (_, snapshot) = fixture();
        let root = snapshot.root.path.clone();
        let view = ViewData::prepare(
            snapshot.clone(),
            root.clone(),
            SizeMetric::TotalLoc,
            24,
            String::new(),
            Sort::Size,
        );
        let nested = view.rows.iter().find(|row| row.directory).unwrap();
        assert_eq!(nested.name, "src/nested");
        let child = ViewData::prepare(
            snapshot,
            nested.path.clone(),
            SizeMetric::TotalLoc,
            24,
            String::new(),
            Sort::Size,
        );
        assert_eq!(child.crumbs.len(), 3);
        assert_eq!(child.crumbs[0].1, root);
        assert_eq!(child.rows[0].name, "main.rs");
        assert!(
            !child.tiles.is_empty(),
            "file-only directories must have a map"
        );
    }
    #[test]
    fn metric_changes_recompute_shares_and_sorting_without_scanning() {
        let (_, snapshot) = fixture();
        let root = snapshot.root.path.clone();
        let total = ViewData::prepare(
            snapshot.clone(),
            root.clone(),
            SizeMetric::TotalLoc,
            24,
            String::new(),
            Sort::Size,
        );
        let files = ViewData::prepare(
            snapshot,
            root,
            SizeMetric::FileCount,
            24,
            String::new(),
            Sort::Size,
        );
        assert!((total.rows.iter().map(|row| row.percent).sum::<f32>() - 100.).abs() < 0.01);
        assert!(
            files
                .rows
                .iter()
                .all(|row| (row.percent - 50.).abs() < 0.01)
        );
        assert_eq!(
            files
                .languages
                .iter()
                .find(|language| language.language == "Rust")
                .unwrap()
                .percent,
            50.
        );
    }
    #[test]
    fn global_search_finds_nested_files_and_invalid_navigation_falls_back_to_root() {
        let (_, snapshot) = fixture();
        let view = ViewData::prepare(
            snapshot.clone(),
            PathBuf::from("/missing"),
            SizeMetric::TotalLoc,
            24,
            "MAIN.RS".into(),
            Sort::Name,
        );
        assert_eq!(view.path, snapshot.root.path);
        assert_eq!(view.search_count, 1);
        assert_eq!(view.rows[0].name, "src/nested/main.rs");
        assert!(!view.rows[0].directory);
        assert!(
            snapshot
                .row(&view.rows[0].path, SizeMetric::TotalLoc, 1)
                .is_some()
        );
    }
    #[test]
    fn csv_exports_values_and_escapes_quoted_paths() {
        let (_, snapshot) = fixture();
        let mut view = ViewData::prepare(
            snapshot.clone(),
            snapshot.root.path.clone(),
            SizeMetric::TotalLoc,
            24,
            String::new(),
            Sort::Name,
        );
        view.rows[0].path = PathBuf::from("a,\"quoted\".rs");
        let csv = view.summary_csv(SizeMetric::TotalLoc);
        assert!(csv.contains("\"a,\"\"quoted\"\".rs\""));
        assert_eq!(csv.lines().count(), view.rows.len() + 1);
        assert!(csv.starts_with("path,kind,Total LOC,files,code,comments,blank,share_percent"));
    }
    #[test]
    fn preferences_migrate_defaults_and_bound_recents() {
        let mut prefs: Preferences = serde_json::from_str("{}").unwrap();
        assert!(prefs.dark);
        assert!(prefs.filters.parse().unwrap().respect_gitignore);
        for i in 0..12 {
            prefs.remember(Source::Folder(format!("/repo{i}").into()));
        }
        prefs.remember(Source::Folder("/repo11".into()));
        assert_eq!(prefs.recent.len(), 8);
        assert_eq!(prefs.recent[0], Source::Folder("/repo11".into()));
        assert_eq!(number(1234567), "1,234,567");
    }
}
