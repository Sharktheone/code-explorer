use crate::{
    jobs::{Jobs, Progress},
    model::{self, FilterDraft, Preferences, Row, Snapshot, Sort, Source, ViewData, number},
};
use code_explorer_core::{
    LanguageBreakdown, LanguageRegistry, SizeMetric, visualization::AttentionLevel,
};
use gpui::{prelude::*, *};
use gpui_component::{
    Disableable, Icon, IconName, Selectable, Sizable, Theme, ThemeMode,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputEvent, InputState},
    resizable::{h_resizable, resizable_panel},
    slider::{Slider, SliderEvent, SliderState},
    spinner::Spinner,
    switch::Switch,
    tooltip::Tooltip,
    v_flex,
};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::Arc,
    time::{Duration, Instant},
};

actions!(
    code_explorer,
    [
        OpenFolder,
        Find,
        Refresh,
        Up,
        Cancel,
        TotalMetric,
        CodeMetric,
        FileMetric,
        NextRow,
        PreviousRow,
        ActivateSelection
    ]
);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Pane {
    Split,
    List,
    Map,
}

pub struct CodeExplorer {
    jobs: Jobs,
    prefs: Preferences,
    snapshot: Option<Arc<Snapshot>>,
    view: Option<Arc<ViewData>>,
    source: Option<Source>,
    requested_source: Option<Source>,
    current_path: Option<PathBuf>,
    source_input: Entity<InputState>,
    search_input: Entity<InputState>,
    filter_inputs: Vec<Entity<InputState>>,
    filter_hidden: bool,
    filter_ignore_disabled: bool,
    filter_dirty: bool,
    slider: Entity<SliderState>,
    focus: FocusHandle,
    filters_open: bool,
    source_open: bool,
    warnings_open: bool,
    pane: Pane,
    sort: Sort,
    selected: Option<Row>,
    hovered: Option<PathBuf>,
    error: Option<String>,
    retryable: bool,
    requested_reclone: bool,
    notice: Option<String>,
    progress: Progress,
    poll_generation: u64,
    view_generation: u64,
    search_generation: u64,
    tile_generation: u64,
    view_loading: bool,
    scanned_at: Option<Instant>,
    last_elapsed: Duration,
    scrolls: HashMap<PathBuf, UniformListScrollHandle>,
}

impl CodeExplorer {
    pub fn new(
        registry: Arc<LanguageRegistry>,
        mut prefs: Preferences,
        source: Option<anyhow::Result<Source>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        prefs.tile_limit = prefs.tile_limit.clamp(1, 100);
        let source_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Folder path or https://github.com/owner/repository")
        });
        let search_input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Find files or folders…  Ctrl+F")
                .clean_on_escape()
        });
        let fields = [
            &prefs.filters.include_extensions,
            &prefs.filters.exclude_extensions,
            &prefs.filters.include_languages,
            &prefs.filters.exclude_languages,
            &prefs.filters.exclude_dirs,
            &prefs.filters.max_depth,
        ];
        let placeholders = [
            "rs, ts, py",
            "lock, svg",
            "Rust, TypeScript",
            "Markdown",
            "target, node_modules",
            "Unlimited",
        ];
        let filter_inputs = fields
            .iter()
            .zip(placeholders)
            .map(|(value, placeholder)| {
                cx.new(|cx| {
                    InputState::new(window, cx)
                        .placeholder(placeholder)
                        .default_value((*value).clone())
                })
            })
            .collect::<Vec<_>>();
        let slider = cx.new(|_| {
            SliderState::new()
                .min(1.)
                .max(100.)
                .step(1.)
                .default_value(prefs.tile_limit as f32)
        });
        cx.subscribe_in(&source_input, window, |this, _, event, _, cx| {
            if let InputEvent::PressEnter { .. } = event {
                this.open_input(cx);
            }
        })
        .detach();
        cx.subscribe_in(&search_input, window, |this, _, event, _, cx| {
            if matches!(event, InputEvent::Change) {
                this.debounce_search(cx);
            }
        })
        .detach();
        for input in &filter_inputs {
            cx.subscribe_in(input, window, |this, _, event, _, cx| {
                if matches!(event, InputEvent::Change) {
                    this.filter_dirty = true;
                    cx.notify();
                }
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.apply_filters(cx);
                }
            })
            .detach();
        }
        cx.subscribe(&slider, |this, _, event, cx| {
            let SliderEvent::Change(value) = event;
            this.prefs.tile_limit = value.start().round() as usize;
            this.tile_generation += 1;
            let generation = this.tile_generation;
            cx.spawn(async move |this, cx| {
                cx.background_executor()
                    .timer(Duration::from_millis(120))
                    .await;
                let _ = this.update(cx, |this, cx| {
                    if this.tile_generation == generation {
                        this.persist();
                        this.request_view(cx);
                    }
                });
            })
            .detach();
        })
        .detach();
        let focus = cx.focus_handle();
        focus.focus(window);
        let mut this = Self {
            jobs: Jobs::new(registry),
            filter_hidden: prefs.filters.include_hidden,
            filter_ignore_disabled: prefs.filters.ignore_disabled,
            prefs,
            snapshot: None,
            view: None,
            source: None,
            requested_source: None,
            current_path: None,
            source_input,
            search_input,
            filter_inputs,
            slider,
            focus,
            filters_open: false,
            source_open: true,
            warnings_open: false,
            pane: Pane::Split,
            sort: Sort::Size,
            selected: None,
            hovered: None,
            error: None,
            retryable: false,
            requested_reclone: false,
            notice: None,
            filter_dirty: false,
            progress: Progress::default(),
            poll_generation: 0,
            view_generation: 0,
            search_generation: 0,
            tile_generation: 0,
            view_loading: false,
            scanned_at: None,
            last_elapsed: Duration::ZERO,
            scrolls: HashMap::new(),
        };
        if let Some(source) = source {
            match source {
                Ok(source) => {
                    this.source_input
                        .update(cx, |input, cx| input.set_value(source.label(), window, cx));
                    this.start(source, false, cx);
                }
                Err(error) => this.error = Some(format!("{error:#}")),
            }
        }
        this
    }
    fn persist(&self) {
        self.jobs.save(self.prefs.clone());
    }
    fn open_input(&mut self, cx: &mut Context<Self>) {
        match Source::parse(self.source_input.read(cx).value().as_str()) {
            Ok(source) => self.start(source, false, cx),
            Err(error) => {
                self.retryable = false;
                self.error = Some(error.to_string());
                cx.notify();
            }
        }
    }
    fn browse(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        cx.spawn_in(window, async |this, cx| {
            if let Some(folder) = rfd::AsyncFileDialog::new()
                .set_title("Open a code folder")
                .pick_folder()
                .await
            {
                let path = folder.path().to_path_buf();
                let _ = this.update_in(cx, |this, window, cx| {
                    this.source_input.update(cx, |input, cx| {
                        input.set_value(path.display().to_string(), window, cx)
                    });
                    this.start(Source::Folder(path), false, cx);
                });
            }
        })
        .detach();
    }
    fn start(&mut self, source: Source, reclone: bool, cx: &mut Context<Self>) {
        let filters = match self.prefs.filters.parse() {
            Ok(filters) => filters,
            Err(error) => {
                self.retryable = false;
                self.error = Some(error.to_string());
                cx.notify();
                return;
            }
        };
        self.error = None;
        self.retryable = false;
        self.requested_reclone = reclone;
        self.notice = None;
        self.progress = Progress {
            stage: "Waiting for indexer".into(),
            detail: source.label(),
            ..Default::default()
        };
        self.requested_source = Some(source.clone());
        self.jobs.start(source, filters, reclone);
        self.poll_generation += 1;
        let generation = self.poll_generation;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(75))
                    .await;
                let keep_polling = this
                    .update(cx, |this, cx| {
                        if this.poll_generation != generation {
                            return false;
                        }
                        if let Some(progress) = this.jobs.progress() {
                            this.progress = progress;
                        }
                        if let Some(active) = &this.jobs.active {
                            this.last_elapsed = active.started.elapsed();
                        }
                        if let Some(completion) = this.jobs.poll() {
                            match completion.result {
                                Ok(snapshot) => {
                                    let same = this.source.as_ref() == Some(&completion.source);
                                    this.current_path = if same {
                                        this.current_path
                                            .take()
                                            .filter(|p| snapshot.directory(p).is_some())
                                    } else {
                                        None
                                    }
                                    .or_else(|| Some(snapshot.root.path.clone()));
                                    // Releasing a large previous tree also happens away from the UI thread.
                                    let previous = this.snapshot.replace(snapshot);
                                    cx.background_executor()
                                        .spawn(async move {
                                            drop(previous);
                                        })
                                        .detach();
                                    this.source = Some(completion.source.clone());
                                    this.prefs.remember(completion.source);
                                    this.persist();
                                    this.scanned_at = Some(Instant::now());
                                    this.source_open = false;
                                    this.selected = None;
                                    this.warnings_open = false;
                                    this.request_view(cx);
                                }
                                Err(error) => {
                                    this.error = Some(error);
                                    this.retryable = true;
                                }
                            }
                        }
                        cx.notify();
                        this.jobs.active.is_some()
                    })
                    .unwrap_or(false);
                if !keep_polling {
                    break;
                }
            }
        })
        .detach();
        cx.notify();
    }
    fn refresh(&mut self, reclone: bool, cx: &mut Context<Self>) {
        if let Some(source) = self
            .jobs
            .active
            .as_ref()
            .map(|job| job.source.clone())
            .or_else(|| self.source.clone())
            .or_else(|| self.requested_source.clone())
        {
            self.start(source, reclone, cx);
        }
    }
    fn cancel(&mut self, cx: &mut Context<Self>) {
        if self.jobs.active.is_some() {
            self.jobs.cancel();
            self.poll_generation += 1;
            self.notice = Some(
                if self.snapshot.is_some() {
                    "Cancelled · previous results kept"
                } else {
                    "Cancelled"
                }
                .into(),
            );
        } else {
            self.selected = None;
            self.warnings_open = false;
        }
        cx.notify();
    }
    fn request_view(&mut self, cx: &mut Context<Self>) {
        let Some(snapshot) = self.snapshot.clone() else {
            cx.notify();
            return;
        };
        let path = self
            .current_path
            .clone()
            .unwrap_or_else(|| snapshot.root.path.clone());
        let metric = self.prefs.metric;
        let limit = self.prefs.tile_limit;
        let query = self.search_input.read(cx).value().to_string();
        let sort = self.sort;
        self.view_generation += 1;
        let generation = self.view_generation;
        self.view_loading = true;
        let prepare = cx.background_executor().spawn(async move {
            Arc::new(ViewData::prepare(
                snapshot, path, metric, limit, query, sort,
            ))
        });
        cx.spawn(async move |this, cx| {
            let prepared = prepare.await;
            let _ = this.update(cx, |this, cx| {
                if this.view_generation == generation {
                    let previous = this.view.replace(prepared);
                    cx.background_executor()
                        .spawn(async move {
                            drop(previous);
                        })
                        .detach();
                    this.view_loading = false;
                    this.hovered = None;
                    cx.notify();
                } else {
                    cx.background_executor()
                        .spawn(async move {
                            drop(prepared);
                        })
                        .detach();
                }
            });
        })
        .detach();
        cx.notify();
    }
    fn debounce_search(&mut self, cx: &mut Context<Self>) {
        self.search_generation += 1;
        let generation = self.search_generation;
        cx.spawn(async move |this, cx| {
            cx.background_executor()
                .timer(Duration::from_millis(180))
                .await;
            let _ = this.update(cx, |this, cx| {
                if this.search_generation == generation {
                    this.request_view(cx);
                }
            });
        })
        .detach();
    }
    fn navigate(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.current_path = Some(path);
        self.selected = None;
        self.request_view(cx);
    }
    fn select_row(&mut self, forward: bool, cx: &mut Context<Self>) {
        let Some(view) = &self.view else {
            return;
        };
        if view.rows.is_empty() {
            return;
        }
        let index = self
            .selected
            .as_ref()
            .and_then(|selected| view.rows.iter().position(|row| row.path == selected.path));
        let next = match index {
            Some(i) if forward => (i + 1).min(view.rows.len() - 1),
            Some(i) => i.saturating_sub(1),
            None => 0,
        };
        self.selected = Some(view.rows[next].clone());
        if let Some(scroll) = self.scrolls.get(&view.path) {
            scroll.scroll_to_item(next, ScrollStrategy::Top);
        }
        cx.notify();
    }
    fn go_up(&mut self, cx: &mut Context<Self>) {
        if let (Some(snapshot), Some(path)) = (&self.snapshot, &self.current_path)
            && *path != snapshot.root.path
            && let Some(parent) = path.parent()
        {
            self.navigate(parent.to_path_buf(), cx);
        }
    }
    fn metric(&mut self, metric: SizeMetric, cx: &mut Context<Self>) {
        self.prefs.metric = metric;
        self.persist();
        self.request_view(cx);
    }
    fn read_filters(&self, cx: &App) -> FilterDraft {
        let values: Vec<_> = self
            .filter_inputs
            .iter()
            .map(|input| input.read(cx).value().to_string())
            .collect();
        FilterDraft {
            include_extensions: values[0].clone(),
            exclude_extensions: values[1].clone(),
            include_languages: values[2].clone(),
            exclude_languages: values[3].clone(),
            exclude_dirs: values[4].clone(),
            max_depth: values[5].clone(),
            include_hidden: self.filter_hidden,
            ignore_disabled: self.filter_ignore_disabled,
        }
    }
    fn apply_filters(&mut self, cx: &mut Context<Self>) {
        let filters = self.read_filters(cx);
        if let Err(error) = filters.parse() {
            self.retryable = false;
            self.error = Some(error.to_string());
            cx.notify();
            return;
        }
        self.prefs.filters = filters;
        self.filter_dirty = false;
        self.error = None;
        self.persist();
        self.refresh(false, cx);
        cx.notify();
    }
    fn sync_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let values = [
            &self.prefs.filters.include_extensions,
            &self.prefs.filters.exclude_extensions,
            &self.prefs.filters.include_languages,
            &self.prefs.filters.exclude_languages,
            &self.prefs.filters.exclude_dirs,
            &self.prefs.filters.max_depth,
        ];
        for (input, value) in self.filter_inputs.iter().zip(values) {
            input.update(cx, |input, cx| input.set_value(value.clone(), window, cx));
        }
        self.filter_hidden = self.prefs.filters.include_hidden;
        self.filter_ignore_disabled = self.prefs.filters.ignore_disabled;
        self.filter_dirty = false;
    }
    fn reset_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.prefs.filters = FilterDraft::default();
        self.sync_filters(window, cx);
        self.persist();
        self.refresh(false, cx);
    }
    fn exclude(
        &mut self,
        path: Option<PathBuf>,
        language: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(path) = path {
            self.prefs.filters.exclude_dirs = model::append_filter(
                &self.prefs.filters.exclude_dirs,
                &path.display().to_string(),
            );
        }
        if let Some(language) = language {
            self.prefs.filters.exclude_languages =
                model::append_filter(&self.prefs.filters.exclude_languages, &language);
        }
        self.sync_filters(window, cx);
        self.persist();
        self.refresh(false, cx);
    }
    fn isolate(&mut self, language: String, window: &mut Window, cx: &mut Context<Self>) {
        if self.prefs.filters.include_languages == language {
            self.prefs.filters.include_languages.clear();
        } else {
            self.prefs.filters.include_languages = language;
        }
        self.sync_filters(window, cx);
        self.persist();
        self.refresh(false, cx);
    }
    fn activate_row(&mut self, row: Row, window: &mut Window, cx: &mut Context<Self>) {
        self.focus.focus(window);
        if row.directory {
            self.search_input
                .update(cx, |input, cx| input.set_value("", window, cx));
            self.navigate(row.path, cx);
        } else {
            self.selected = Some(row);
            cx.notify();
        }
    }
    fn copy(&mut self, text: String, message: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.notice = Some(message.into());
        cx.notify();
    }
    fn export(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(view) = self.view.clone() else {
            return;
        };
        let csv = cx
            .background_executor()
            .spawn(async move { view.summary_csv(view.metric) });
        cx.spawn_in(window, async move |this, cx| {
            if let Some(file) = rfd::AsyncFileDialog::new()
                .set_file_name("code-explorer.csv")
                .add_filter("CSV", &["csv"])
                .save_file()
                .await
            {
                let path = file.path().to_path_buf();
                let csv = csv.await;
                let result = cx
                    .background_executor()
                    .spawn(async move { std::fs::write(path, csv) })
                    .await;
                let _ = this.update(cx, |this, cx| {
                    match result {
                        Ok(()) => this.notice = Some("CSV exported".into()),
                        Err(error) => {
                            this.error = Some(format!("Export failed: {error}"));
                            this.retryable = false;
                        }
                    }
                    cx.notify();
                });
            }
        })
        .detach();
    }
    fn render_toolbar(&self, compact: bool, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Paint::new(self.prefs.dark);
        let at_root = self.view.as_ref().is_none_or(|view| view.crumbs.len() <= 1);
        let crumbs = self
            .view
            .as_ref()
            .map(|view| view.crumbs.clone())
            .unwrap_or_default();
        h_flex()
            .h(px(44.))
            .px_3()
            .gap_2()
            .flex_shrink_0()
            .border_b_1()
            .border_color(p.border)
            .child(
                div()
                    .id("app-mark")
                    .flex_shrink_0()
                    .text_color(p.accent)
                    .child(Icon::new(IconName::ChartPie).small())
                    .tooltip(|window, cx| Tooltip::new("Code Explorer").build(window, cx)),
            )
            .when(self.view.is_none(), |el| {
                el.child(
                    div()
                        .text_sm()
                        .font_weight(FontWeight::MEDIUM)
                        .child("Code Explorer"),
                )
            })
            .when(self.view.is_some(), |el| {
                el.child(
                    Button::new("up")
                        .small()
                        .ghost()
                        .icon(IconName::ArrowLeft)
                        .tooltip("Parent directory · Alt+Left")
                        .disabled(at_root)
                        .on_click(cx.listener(|this, _, _, cx| this.go_up(cx))),
                )
            })
            .child(
                h_flex()
                    .gap_1()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .children(crumbs.into_iter().enumerate().map(|(i, (label, path))| {
                        let tooltip = path.display().to_string();
                        h_flex()
                            .gap_1()
                            .flex_shrink_0()
                            .when(i > 0, |el| {
                                el.child(
                                    Icon::new(IconName::ChevronRight)
                                        .xsmall()
                                        .text_color(p.muted),
                                )
                            })
                            .child(
                                Button::new(("crumb", i))
                                    .small()
                                    .ghost()
                                    .label(label)
                                    .tooltip(tooltip)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.navigate(path.clone(), cx)
                                    })),
                            )
                    })),
            )
            .when(self.view_loading, |el| el.child(Spinner::new().small()))
            .when(self.view.is_some(), |el| {
                el.child(
                    h_flex()
                        .gap_1()
                        .p(px(2.))
                        .rounded_md()
                        .bg(p.raised)
                        .flex_shrink_0()
                        .children(
                            [
                                (
                                    SizeMetric::TotalLoc,
                                    if compact { "LOC" } else { "Total LOC" },
                                ),
                                (
                                    SizeMetric::CodeLoc,
                                    if compact { "Code" } else { "Code LOC" },
                                ),
                                (SizeMetric::FileCount, "Files"),
                            ]
                            .into_iter()
                            .enumerate()
                            .map(|(i, (metric, label))| {
                                Button::new(("metric", i))
                                    .small()
                                    .ghost()
                                    .label(label)
                                    .tooltip(metric.label())
                                    .selected(self.prefs.metric == metric)
                                    .on_click(
                                        cx.listener(move |this, _, _, cx| this.metric(metric, cx)),
                                    )
                            }),
                        ),
                )
            })
            .child(
                Button::new("browse")
                    .small()
                    .ghost()
                    .icon(IconName::FolderOpen)
                    .tooltip("Open folder · Ctrl+O")
                    .on_click(cx.listener(|this, _, window, cx| this.browse(window, cx))),
            )
            .child(
                Button::new("source-toggle")
                    .small()
                    .ghost()
                    .icon(IconName::GitHub)
                    .tooltip("Open a path or HTTPS repository")
                    .selected(self.source_open)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.source_open = !this.source_open;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("refresh")
                    .small()
                    .ghost()
                    .icon(IconName::Redo2)
                    .tooltip("Rescan · Ctrl+R")
                    .disabled(self.source.is_none())
                    .on_click(cx.listener(|this, _, _, cx| this.refresh(false, cx))),
            )
            .child(
                Button::new("filters")
                    .small()
                    .ghost()
                    .icon(IconName::Settings2)
                    .tooltip("Scan filters")
                    .when(self.prefs.filters.count() > 0, |button| {
                        button.label(self.prefs.filters.count().to_string())
                    })
                    .selected(self.filters_open)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.filters_open = !this.filters_open;
                        cx.notify();
                    })),
            )
            .child(
                Button::new("theme")
                    .small()
                    .ghost()
                    .icon(if self.prefs.dark {
                        IconName::Sun
                    } else {
                        IconName::Moon
                    })
                    .tooltip("Switch appearance")
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.prefs.dark = !this.prefs.dark;
                        apply_theme(this.prefs.dark, Some(window), cx);
                        this.persist();
                        cx.notify();
                    })),
            )
    }
    fn render_source(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Paint::new(self.prefs.dark);
        h_flex()
            .h(px(44.))
            .px_3()
            .gap_2()
            .border_b_1()
            .border_color(p.border)
            .bg(p.panel)
            .flex_shrink_0()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .child(Input::new(&self.source_input).small()),
            )
            .child(
                Button::new("open-source")
                    .primary()
                    .small()
                    .label("Open & scan")
                    .on_click(cx.listener(|this, _, _, cx| this.open_input(cx))),
            )
            .child(
                Button::new("reclone")
                    .small()
                    .label("Reclone")
                    .tooltip("Clone a fresh copy, preserving the cache until it succeeds")
                    .disabled(!matches!(
                        Source::parse(self.source_input.read(cx).value().as_str()),
                        Ok(Source::Repository(_))
                    ))
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Ok(source @ Source::Repository(_)) =
                            Source::parse(this.source_input.read(cx).value().as_str())
                        {
                            this.start(source, true, cx);
                        }
                    })),
            )
    }
    fn render_languages(&self, view: &ViewData, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Paint::new(self.prefs.dark);
        v_flex()
            .flex_shrink_0()
            .child(
                h_flex()
                    .id("language-summary")
                    .h(px(28.))
                    .px_3()
                    .gap_3()
                    .overflow_x_scroll()
                    .children(view.languages.iter().enumerate().map(|(i, language)| {
                        let name = language.language.clone();
                        let exclude = name.clone();
                        h_flex()
                            .gap_1()
                            .flex_shrink_0()
                            .child(
                                Button::new(("lang", i))
                                    .xsmall()
                                    .ghost()
                                    .icon(Icon::new(IconName::Asterisk).xsmall().text_color(hex(
                                        language.color.as_deref().unwrap_or("#8b949e"),
                                    )))
                                    .label(format!("{} {:.1}%", name, language.percent))
                                    .disabled(name == "Other")
                                    .tooltip(if name == "Other" {
                                        "Other includes small language groups".into()
                                    } else {
                                        format!("Show only {name}")
                                    })
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.isolate(name.clone(), window, cx)
                                    })),
                            )
                            .when(exclude != "Other", |el| {
                                el.child(
                                    Button::new(("exclude-lang", i))
                                        .xsmall()
                                        .ghost()
                                        .icon(IconName::Close)
                                        .tooltip(format!("Exclude {exclude}"))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.exclude(None, Some(exclude.clone()), window, cx)
                                        })),
                                )
                            })
                    })),
            )
            .child(language_bar(&view.languages, px(3.), p.raised))
    }
    fn render_view_controls(
        &self,
        view: &ViewData,
        compact: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = Paint::new(self.prefs.dark);
        let details = format!(
            "{}\n{}\n{} files · {} total lines\n{} code · {} comments · {} blank",
            view.name,
            view.path.display(),
            number(view.totals.files),
            number(view.totals.total_loc),
            number(view.totals.code_loc),
            number(view.totals.comment_loc),
            number(view.totals.blank_loc)
        );
        let summary = if compact {
            format!(
                "{} files · {} LOC",
                number(view.totals.files),
                number(view.totals.total_loc)
            )
        } else {
            format!(
                "{} files · {} LOC · {} code · {} comments · {} blank",
                number(view.totals.files),
                number(view.totals.total_loc),
                number(view.totals.code_loc),
                number(view.totals.comment_loc),
                number(view.totals.blank_loc)
            )
        };
        h_flex()
            .h(px(36.))
            .px_3()
            .gap_3()
            .flex_shrink_0()
            .border_b_1()
            .border_color(p.border)
            .child(
                div().flex_1().min_w(px(140.)).max_w(px(300.)).child(
                    Input::new(&self.search_input)
                        .small()
                        .prefix(Icon::new(IconName::Search).small()),
                ),
            )
            .child(div().flex_1())
            .child(
                div()
                    .id("directory-totals")
                    .text_xs()
                    .text_color(p.muted)
                    .truncate()
                    .child(summary)
                    .tooltip(move |window, cx| Tooltip::new(details.clone()).build(window, cx)),
            )
            .child(
                Button::new("row-bars")
                    .small()
                    .ghost()
                    .icon(IconName::ChartPie)
                    .tooltip("Language mini-bars")
                    .selected(self.prefs.row_bars)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.prefs.row_bars = !this.prefs.row_bars;
                        this.persist();
                        cx.notify();
                    })),
            )
            .children(
                [
                    (Pane::List, "List", IconName::Menu),
                    (Pane::Map, "Map", IconName::Map),
                    (Pane::Split, "Split", IconName::PanelLeft),
                ]
                .into_iter()
                .filter(|(pane, _, _)| !compact || *pane != Pane::Split)
                .map(|(pane, label, icon)| {
                    Button::new(label)
                        .small()
                        .ghost()
                        .icon(icon)
                        .label(label)
                        .selected(
                            self.pane == pane
                                || (compact && self.pane == Pane::Split && pane == Pane::List),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.pane = pane;
                            cx.notify();
                        }))
                }),
            )
    }
    fn render_list(&mut self, view: Arc<ViewData>, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Paint::new(self.prefs.dark);
        let scroll = self.scrolls.entry(view.path.clone()).or_default().clone();
        let count = view.rows.len();
        let header = h_flex()
            .h(px(42.))
            .px_3()
            .gap_2()
            .border_b_1()
            .border_color(p.border)
            .text_xs()
            .text_color(p.muted)
            .child(
                Button::new("sort-name")
                    .xsmall()
                    .ghost()
                    .label(if self.sort == Sort::Name {
                        "Name ↑"
                    } else {
                        "Name"
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.sort = Sort::Name;
                        this.request_view(cx);
                    })),
            )
            .child(div().flex_1())
            .child(
                Button::new("sort-size")
                    .xsmall()
                    .ghost()
                    .label(format!(
                        "{}{}",
                        view.metric.label(),
                        if self.sort == Sort::Size { " ↓" } else { "" }
                    ))
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.sort = Sort::Size;
                        this.request_view(cx);
                    })),
            )
            .child(div().w(px(48.)).flex_shrink_0().text_right().child("Share"))
            .child(
                Button::new("sort-files")
                    .xsmall()
                    .ghost()
                    .label("Files")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.sort = Sort::Files;
                        this.request_view(cx);
                    })),
            )
            .child(div().w(px(24.)));
        let list = uniform_list(
            "directory-rows",
            count,
            cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                let view = this.view.as_ref().unwrap().clone();
                range
                    .filter_map(|i| view.rows.get(i).map(|row| (i, row.clone())))
                    .map(|(i, row)| this.render_row(i, row, view.metric, cx).into_any_element())
                    .collect::<Vec<_>>()
            }),
        )
        .track_scroll(scroll.clone())
        .w_full()
        .h_full()
        .min_h_0();
        v_flex()
            .size_full()
            .min_w_0()
            .min_h_0()
            .bg(p.panel)
            .child(header)
            .when(count == 0, |el| {
                el.child(
                    v_flex()
                        .flex_1()
                        .items_center()
                        .justify_center()
                        .gap_2()
                        .p_6()
                        .child(Icon::new(IconName::Search).text_color(p.muted))
                        .child(if view.searching {
                            "No matching paths"
                        } else {
                            "No indexed files here"
                        })
                        .child(
                            div()
                                .text_sm()
                                .text_color(p.muted)
                                .child(if view.searching {
                                    "Try a shorter file or folder name."
                                } else {
                                    "Try changing the scan filters."
                                }),
                        )
                        .child(
                            Button::new("reset-empty")
                                .small()
                                .label("Reset filters")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.reset_filters(window, cx)
                                })),
                        ),
                )
            })
            .when(count > 0, |el| {
                el.child(
                    div()
                        .relative()
                        .flex_1()
                        .min_h_0()
                        .child(list)
                        .child(gpui_component::scroll::Scrollbar::vertical(&scroll)),
                )
            })
            .child(
                h_flex()
                    .h(px(32.))
                    .px_4()
                    .gap_2()
                    .border_t_1()
                    .border_color(p.border)
                    .text_xs()
                    .text_color(p.muted)
                    .child(if view.searching {
                        format!(
                            "Global search · {} matches{}",
                            number(view.search_count as u64),
                            if view.search_count > 500 {
                                " · showing first 500"
                            } else {
                                ""
                            }
                        )
                    } else {
                        format!("{} items · click folders to explore", number(count as u64))
                    })
                    .child(div().flex_1())
                    .child(div().size_2().rounded_full().bg(hex("#f1b55c")))
                    .child("Largest")
                    .child(div().size_2().rounded_full().bg(hex("#8f9fb5")))
                    .child("Build/vendor"),
            )
    }
    fn render_row(
        &self,
        index: usize,
        row: Row,
        metric: SizeMetric,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let p = Paint::new(self.prefs.dark);
        let hovered = self.hovered.as_ref() == Some(&row.path);
        let selected = self
            .selected
            .as_ref()
            .is_some_and(|selected| selected.path == row.path);
        let hover_path = row.path.clone();
        let tooltip = row.tooltip.clone();
        let activate = row.clone();
        let exclude_path = row.path.clone();
        let attention = match row.attention {
            AttentionLevel::TopTen => hex("#f1b55c"),
            AttentionLevel::TopQuarter => hex("#d2b078"),
            AttentionLevel::TopHalf => hex("#7dbaac"),
            AttentionLevel::Vendor => hex("#8f9fb5"),
            _ => p.border,
        };
        h_flex()
            .id(("row", index))
            .w_full()
            .h(px(68.))
            .gap_3()
            .px_3()
            .border_b_1()
            .border_color(p.border.opacity(0.45))
            .relative()
            .bg(if selected || hovered {
                p.raised
            } else {
                p.panel
            })
            .cursor_pointer()
            .hover(move |style| style.bg(p.raised))
            .on_hover(cx.listener(move |this, active, _, cx| {
                this.hovered = if *active {
                    Some(hover_path.clone())
                } else {
                    None
                };
                cx.notify();
            }))
            .on_click(cx.listener(move |this, _, window, cx| {
                this.activate_row(activate.clone(), window, cx)
            }))
            .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
            .child(div().absolute().left_0().top_0().bottom_0().w(px(2.)).bg(
                if selected || hovered {
                    p.accent
                } else {
                    attention
                },
            ))
            .child(
                Icon::new(if row.directory {
                    IconName::Folder
                } else {
                    IconName::File
                })
                .small()
                .text_color(if row.directory { p.accent } else { p.muted }),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .gap_1()
                    .child(
                        div()
                            .truncate()
                            .font_weight(if row.directory {
                                FontWeight::MEDIUM
                            } else {
                                FontWeight::NORMAL
                            })
                            .child(row.name.clone()),
                    )
                    .child(
                        h_flex()
                            .gap_2()
                            .text_xs()
                            .text_color(p.muted)
                            .child(div().size(px(6.)).rounded_full().bg(hex(&row.color)))
                            .child(row.language.clone())
                            .when(self.prefs.row_bars, |el| {
                                el.child(div().w(px(75.)).child(language_bar(
                                    &row.bars,
                                    px(4.),
                                    p.raised,
                                )))
                            }),
                    ),
            )
            .child(
                div()
                    .w(px(74.))
                    .flex_shrink_0()
                    .text_right()
                    .font_weight(FontWeight::MEDIUM)
                    .child(number(metric.value(&row.totals))),
            )
            .child(
                div()
                    .w(px(48.))
                    .flex_shrink_0()
                    .text_right()
                    .text_xs()
                    .text_color(p.muted)
                    .child(format!("{:.1}%", row.percent)),
            )
            .child(
                div()
                    .w(px(32.))
                    .flex_shrink_0()
                    .text_right()
                    .text_xs()
                    .text_color(p.muted)
                    .child(number(row.totals.files)),
            )
            .when(row.directory, |el| {
                el.child(
                    Button::new(("row-exclude", index))
                        .xsmall()
                        .ghost()
                        .icon(IconName::EyeOff)
                        .tooltip("Exclude this directory")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.exclude(Some(exclude_path.clone()), None, window, cx);
                        })),
                )
            })
            .when(!row.directory, |el| el.child(div().w(px(24.))))
    }
    fn render_map(&self, view: Arc<ViewData>, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Paint::new(self.prefs.dark);
        v_flex()
            .size_full()
            .min_h_0()
            .min_w_0()
            .bg(p.panel)
            .child(
                h_flex()
                    .h(px(42.))
                    .px_4()
                    .gap_3()
                    .border_b_1()
                    .border_color(p.border)
                    .child(
                        div()
                            .text_sm()
                            .font_weight(FontWeight::MEDIUM)
                            .child("Code map"),
                    )
                    .child(div().flex_1())
                    .child(
                        div()
                            .text_xs()
                            .text_color(p.muted)
                            .child(format!("{} tiles", self.prefs.tile_limit)),
                    )
                    .child(div().w(px(110.)).child(Slider::new(&self.slider))),
            )
            .child(
                div()
                    .id("treemap-viewport")
                    .debug_selector(|| "treemap-viewport".into())
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .m_3()
                    .rounded_lg()
                    .overflow_hidden()
                    .bg(p.raised)
                    .when(view.tiles.is_empty(), |el| {
                        el.child(
                            v_flex()
                                .size_full()
                                .items_center()
                                .justify_center()
                                .gap_2()
                                .child(Icon::new(IconName::ChartPie).text_color(p.muted))
                                .child("Nothing to map for this metric")
                                .child(
                                    div()
                                        .text_sm()
                                        .text_color(p.muted)
                                        .child("Try file count or reset the filters."),
                                ),
                        )
                    })
                    .children(view.tiles.iter().enumerate().map(|(i, tile)| {
                        let color = hex(&tile.color);
                        let path = PathBuf::from(&tile.path);
                        let hover_path = path.clone();
                        let tooltip = tile.tooltip.clone();
                        let is_other = tile.path.is_empty();
                        let hovered = !is_other && self.hovered.as_ref() == Some(&path);
                        let selected = self.selected.as_ref().is_some_and(|row| row.path == path);
                        let area = tile.width * tile.height;
                        div()
                            .id(("tile", i))
                            .debug_selector(move || format!("treemap-cell-{i}"))
                            .absolute()
                            .left(relative(tile.x))
                            .top(relative(tile.y))
                            .w(relative(tile.width))
                            .h(relative(tile.height))
                            .min_w_0()
                            .min_h_0()
                            .child(
                                v_flex()
                                    .id(("tile-inner", i))
                                    .debug_selector(move || format!("treemap-face-{i}"))
                                    .size_full()
                                    .min_w_0()
                                    .min_h_0()
                                    .overflow_hidden()
                                    .child(
                                        canvas(
                                            |_, _, _| (),
                                            move |bounds, (), window, _| {
                                                window.paint_quad(treemap_tile_quad(
                                                    bounds,
                                                    color.opacity(if hovered || selected {
                                                        0.40
                                                    } else {
                                                        0.19
                                                    }),
                                                    if hovered || selected {
                                                        p.accent
                                                    } else {
                                                        color.opacity(0.55)
                                                    },
                                                ));
                                            },
                                        )
                                        .absolute()
                                        .top_0()
                                        .left_0()
                                        .size_full(),
                                    )
                                    .cursor_pointer()
                                    .on_hover(cx.listener(move |this, active, _, cx| {
                                        this.hovered = if *active && !is_other {
                                            Some(hover_path.clone())
                                        } else {
                                            None
                                        };
                                        cx.notify();
                                    }))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        if is_other {
                                            this.pane = Pane::List;
                                            this.notice = Some(
                                                "The directory list includes all items".into(),
                                            );
                                            cx.notify();
                                        } else if let Some(row) =
                                            this.snapshot.as_ref().and_then(|snapshot| {
                                                snapshot.row(&path, this.prefs.metric, 1)
                                            })
                                        {
                                            this.activate_row(row, window, cx);
                                        }
                                    }))
                                    .tooltip(move |window, cx| {
                                        Tooltip::new(tooltip.clone()).build(window, cx)
                                    })
                                    .when(
                                        area > 0.008 && tile.width > 0.08 && tile.height > 0.07,
                                        |el| {
                                            el.child(
                                                v_flex()
                                                    .absolute()
                                                    .top(px(15.))
                                                    .left(px(15.))
                                                    .right(px(15.))
                                                    .bottom(px(15.))
                                                    .min_w_0()
                                                    .min_h_0()
                                                    .overflow_hidden()
                                                    .gap_1()
                                                    .child(
                                                        div()
                                                            .truncate()
                                                            .text_sm()
                                                            .font_weight(FontWeight::SEMIBOLD)
                                                            .child(tile.label.clone()),
                                                    )
                                                    .when(
                                                        area > 0.025
                                                            && tile.width > 0.12
                                                            && tile.height > 0.12,
                                                        |el| {
                                                            el.child(
                                                                div()
                                                                    .text_lg()
                                                                    .font_weight(FontWeight::MEDIUM)
                                                                    .child(number(tile.value)),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_xs()
                                                                    .text_color(p.muted)
                                                                    .child(view.metric.label()),
                                                            )
                                                        },
                                                    ),
                                            )
                                        },
                                    ),
                            )
                    })),
            )
            .child(
                h_flex()
                    .h(px(32.))
                    .px_4()
                    .border_t_1()
                    .border_color(p.border)
                    .text_xs()
                    .text_color(p.muted)
                    .child("Area = selected metric · color = language · click to explore"),
            )
    }
    fn render_filters(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Paint::new(self.prefs.dark);
        v_flex().w(px(280.)).flex_shrink_0().h_full().border_l_1().border_color(p.border).bg(p.panel)
            .child(h_flex().h(px(52.)).px_4().gap_2().border_b_1().border_color(p.border)
                .child(div().font_weight(FontWeight::SEMIBOLD).child("Scan filters"))
                .child(div().flex_1())
                .child(Button::new("close-filters").small().ghost().icon(IconName::Close)
                    .on_click(cx.listener(|this, _, _, cx| { this.filters_open = false; cx.notify(); }))))
            .child(v_flex().id("filter-fields").flex_1().min_h_0().overflow_y_scroll().p_4().gap_4()
                .child(div().text_xs().text_color(p.muted).child("Edit filters, then apply them together. The current scan stays available."))
                .children(["Include extensions", "Exclude extensions", "Include languages", "Exclude languages", "Exclude directories", "Maximum depth"]
                    .into_iter().enumerate().map(|(i,label)| v_flex().gap_2()
                        .child(div().text_xs().font_weight(FontWeight::MEDIUM).child(label))
                        .child(Input::new(&self.filter_inputs[i]).small())))
                .child(Switch::new("hidden").small().label("Include hidden files").checked(self.filter_hidden)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| { this.filter_hidden = *checked; this.filter_dirty = true; cx.notify(); })))
                .child(Switch::new("gitignore").small().label("Respect .gitignore").checked(!self.filter_ignore_disabled)
                    .on_click(cx.listener(|this, checked: &bool, _, cx| { this.filter_ignore_disabled = !*checked; this.filter_dirty = true; cx.notify(); })))
                .child(div().text_xs().text_color(p.muted).child("Separate values with commas. Directory filters match path text. Git metadata is always skipped.")))
            .child(v_flex().p_4().gap_2().border_t_1().border_color(p.border)
                .child(Button::new("apply-filters").primary().label(if self.filter_dirty { "Apply changes" } else { "Apply filters" })
                    .on_click(cx.listener(|this, _, _, cx| this.apply_filters(cx))))
                .child(Button::new("reset-filters").ghost().label("Reset all filters")
                    .on_click(cx.listener(|this, _, window, cx| this.reset_filters(window,cx)))))
    }
    fn render_inspector(&self, row: Row, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Paint::new(self.prefs.dark);
        let copy_path = row.path.clone();
        let reveal_path = row.path.clone();
        let exclude_language = row.language.clone();
        v_flex()
            .px_5()
            .py_3()
            .gap_3()
            .border_t_1()
            .border_color(p.border)
            .bg(p.panel)
            .flex_shrink_0()
            .child(
                h_flex()
                    .gap_3()
                    .child(
                        Icon::new(IconName::File)
                            .small()
                            .text_color(hex(&row.color)),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_weight(FontWeight::MEDIUM)
                            .child(row.path.display().to_string()),
                    )
                    .child(
                        Button::new("copy-file")
                            .small()
                            .ghost()
                            .icon(IconName::Copy)
                            .label("Copy path")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.copy(copy_path.display().to_string(), "Path copied", cx)
                            })),
                    )
                    .child(
                        Button::new("reveal-file")
                            .small()
                            .ghost()
                            .icon(IconName::ExternalLink)
                            .label("Reveal")
                            .on_click(move |_, _, cx| cx.reveal_path(&reveal_path)),
                    )
                    .child(
                        Button::new("exclude-file-language")
                            .small()
                            .ghost()
                            .label(format!("Exclude {}", row.language))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.exclude(None, Some(exclude_language.clone()), window, cx)
                            })),
                    )
                    .child(
                        Button::new("close-inspector")
                            .small()
                            .ghost()
                            .icon(IconName::Close)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.selected = None;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                h_flex()
                    .gap_6()
                    .text_xs()
                    .text_color(p.muted)
                    .child(row.language)
                    .child(format!("{} lines", number(row.totals.total_loc)))
                    .child(format!("{} code", number(row.totals.code_loc)))
                    .child(format!("{} comments", number(row.totals.comment_loc)))
                    .child(format!("{} blank", number(row.totals.blank_loc))),
            )
    }
    fn render_welcome(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Paint::new(self.prefs.dark);
        v_flex()
            .flex_1()
            .h_full()
            .min_h_0()
            .items_center()
            .justify_center()
            .gap_6()
            .p_8()
            .child(
                div()
                    .size(px(64.))
                    .rounded_2xl()
                    .bg(p.accent.opacity(0.12))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        Icon::new(IconName::ChartPie)
                            .size(px(32.))
                            .text_color(p.accent),
                    ),
            )
            .child(
                v_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .text_3xl()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Get to know your codebase"),
                    )
                    .child(
                        div()
                            .text_color(p.muted)
                            .child("Explore its structure, languages, and where the code lives."),
                    ),
            )
            .child(
                Button::new("welcome-open")
                    .primary()
                    .icon(IconName::FolderOpen)
                    .label("Choose a folder")
                    .on_click(cx.listener(|this, _, window, cx| this.browse(window, cx))),
            )
            .when(!self.prefs.recent.is_empty(), |el| {
                el.child(
                    v_flex()
                        .w(px(560.))
                        .max_w_full()
                        .gap_2()
                        .child(div().text_xs().text_color(p.muted).child("RECENT SOURCES"))
                        .children(self.prefs.recent.iter().take(4).enumerate().map(
                            |(i, source)| {
                                let source = source.clone();
                                Button::new(("recent", i))
                                    .ghost()
                                    .icon(if matches!(source, Source::Repository(_)) {
                                        IconName::GitHub
                                    } else {
                                        IconName::Folder
                                    })
                                    .label(source.label())
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.source_input.update(cx, |input, cx| {
                                            input.set_value(source.label(), window, cx)
                                        });
                                        this.start(source.clone(), false, cx);
                                    }))
                            },
                        )),
                )
            })
            .child(
                div().text_xs().text_color(p.muted).child(
                    "Ctrl+O  Open folder     Ctrl+F  Find paths     1 / 2 / 3  Change metric",
                ),
            )
    }
    fn render_initial_loading(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Paint::new(self.prefs.dark);
        v_flex()
            .flex_1()
            .h_full()
            .min_h_0()
            .p_6()
            .gap_5()
            .child(
                h_flex()
                    .gap_3()
                    .child(Spinner::new().color(p.accent))
                    .child(
                        v_flex()
                            .gap_1()
                            .child(
                                div()
                                    .text_lg()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child(self.progress.stage.clone()),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(p.muted)
                                    .child("You can open another source or cancel at any time."),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .gap_4()
                    .flex_1()
                    .min_h_0()
                    .child(v_flex().w(relative(0.42)).gap_2().children((0..7).map(|i| {
                        h_flex()
                            .h(px(60.))
                            .p_4()
                            .gap_4()
                            .rounded_md()
                            .bg(p.panel)
                            .child(
                                div()
                                    .h_3()
                                    .w(relative(0.45 + (i % 3) as f32 * 0.1))
                                    .rounded_sm()
                                    .bg(p.raised),
                            )
                            .child(div().flex_1())
                            .child(div().h_3().w_12().rounded_sm().bg(p.raised))
                    })))
                    .child(
                        div()
                            .flex_1()
                            .h_full()
                            .rounded_lg()
                            .bg(p.panel)
                            .p_4()
                            .child(div().size_full().rounded_md().bg(p.raised)),
                    ),
            )
            .child(
                Button::new("cancel-initial")
                    .w(px(140.))
                    .small()
                    .label("Cancel scan")
                    .on_click(cx.listener(|this, _, _, cx| this.cancel(cx))),
            )
    }
    fn render_status(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Paint::new(self.prefs.dark);
        let busy = self.jobs.active.is_some();
        let elapsed = if let Some(active) = &self.jobs.active {
            active.started.elapsed()
        } else {
            self.last_elapsed
        };
        let skipped = self
            .snapshot
            .as_ref()
            .map(|snapshot| snapshot.skipped)
            .unwrap_or(0);
        v_flex().flex_shrink_0().border_t_1().border_color(p.border).bg(p.panel)
            .when(busy && self.progress.fraction.is_some(), |el| el.child(div().h(px(3.)).bg(p.raised)
                .child(div().h_full().w(relative(self.progress.fraction.unwrap_or(0.).clamp(0.,1.))).bg(p.accent))))
            .child(h_flex().h(px(if busy { 62. } else { 38. })).px_5().gap_3()
                .when(busy, |el| el.child(Spinner::new().small())
                    .child(v_flex().flex_1().min_w_0().gap_1()
                        .child(h_flex().gap_3().text_sm().child(self.progress.stage.clone())
                            .child(div().text_xs().text_color(p.muted).child(format!("{} files · {} lines · {} skipped · {:.1}s",
                                number(self.progress.files),number(self.progress.lines),number(self.progress.skipped),elapsed.as_secs_f32()))))
                        .child(div().text_xs().truncate().text_color(p.muted).child(self.progress.detail.clone())))
                    .child(Button::new("cancel-job").small().label("Cancel").on_click(cx.listener(|this, _, _, cx| this.cancel(cx)))))
                .when(!busy, |el| el.child(Icon::new(if self.error.is_some() { IconName::TriangleAlert } else { IconName::CircleCheck }).xsmall().text_color(p.muted))
                    .child(div().text_xs().text_color(p.muted).child(if let Some(snapshot) = &self.snapshot {
                        format!("{} / {} files indexed · {:.2}s scan",number(snapshot.root.totals.files),number(snapshot.visited),elapsed.as_secs_f32())
                    } else { "Ready to explore".into() }))
                    .when(skipped > 0, |el| el.child(Button::new("skipped").xsmall().ghost().label(format!("{skipped} skipped"))
                        .on_click(cx.listener(|this, _, _, cx| { this.warnings_open = !this.warnings_open; cx.notify(); }))))
                    .child(div().flex_1())
                    .when(self.view.is_some(), |el| el.child(Button::new("copy-summary").xsmall().ghost().icon(IconName::Copy).label("Copy summary")
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(view) = &this.view {
                                let summary = format!("{}\n{} files · {} total LOC · {} code · {} comments · {} blank\n{}",
                                    view.path.display(),number(view.totals.files),number(view.totals.total_loc),number(view.totals.code_loc),number(view.totals.comment_loc),number(view.totals.blank_loc),
                                    view.languages.iter().map(|l| format!("{} {:.1}%",l.language,l.percent)).collect::<Vec<_>>().join(" · "));
                                this.copy(summary,"Summary copied",cx);
                            }
                        })))
                        .child(Button::new("export-csv").xsmall().ghost().label("Export CSV…").on_click(cx.listener(|this, _, window, cx| this.export(window,cx)))))))
    }
}

impl Render for CodeExplorer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let p = Paint::new(self.prefs.dark);
        let compact =
            window.viewport_size().width < px(if self.filters_open { 1250. } else { 1000. });
        let view = self.view.clone();
        let busy = self.jobs.active.is_some();
        let content = if let Some(view) = view {
            let show_map = !view.searching
                && (self.pane == Pane::Map || (!compact && self.pane == Pane::Split));
            let show_list =
                self.pane != Pane::Map || view.searching || (!compact && self.pane == Pane::Split);
            let body = if show_map && show_list {
                h_resizable("explorer-split")
                    .child(
                        resizable_panel()
                            .size(px(480.))
                            .size_range(px(310.)..px(1200.))
                            .child(self.render_list(view.clone(), cx)),
                    )
                    .child(
                        resizable_panel()
                            .size_range(px(220.)..px(1800.))
                            .child(self.render_map(view.clone(), cx)),
                    )
                    .into_any_element()
            } else if show_map {
                self.render_map(view.clone(), cx).into_any_element()
            } else {
                self.render_list(view.clone(), cx).into_any_element()
            };
            v_flex()
                .flex_1()
                .h_full()
                .min_w_0()
                .min_h_0()
                .child(self.render_languages(&view, cx))
                .child(self.render_view_controls(&view, compact, cx))
                .child(div().flex_1().min_h_0().child(body))
                .when_some(self.selected.clone(), |el, row| {
                    el.child(self.render_inspector(row, cx))
                })
                .into_any_element()
        } else if busy || self.view_loading {
            self.render_initial_loading(cx).into_any_element()
        } else {
            self.render_welcome(cx).into_any_element()
        };
        v_flex().id("code-explorer").key_context("CodeExplorer").track_focus(&self.focus)
            .size_full().min_h_0().bg(p.bg).text_color(p.text).text_sm()
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                if let Some(path) = paths.paths().first() {
                    this.source_input.update(cx, |input,cx| input.set_value(path.display().to_string(),window,cx));
                    this.start(Source::Folder(path.clone()),false,cx);
                }
            }))
            .on_action(cx.listener(|this, _: &NextRow, _, cx| this.select_row(true,cx)))
            .on_action(cx.listener(|this, _: &PreviousRow, _, cx| this.select_row(false,cx)))
            .on_action(cx.listener(|this, _: &ActivateSelection, window, cx| {
                if let Some(row) = this.selected.clone() { this.activate_row(row,window,cx); }
            }))
            .on_action(cx.listener(|this, _: &OpenFolder, window, cx| this.browse(window,cx)))
            .on_action(cx.listener(|this, _: &Find, window, cx| this.search_input.update(cx, |input,cx| input.focus(window,cx))))
            .on_action(cx.listener(|this, _: &Refresh, _, cx| this.refresh(false,cx)))
            .on_action(cx.listener(|this, _: &Up, _, cx| this.go_up(cx)))
            .on_action(cx.listener(|this, _: &Cancel, _, cx| this.cancel(cx)))
            .on_action(cx.listener(|this, _: &TotalMetric, _, cx| this.metric(SizeMetric::TotalLoc,cx)))
            .on_action(cx.listener(|this, _: &CodeMetric, _, cx| this.metric(SizeMetric::CodeLoc,cx)))
            .on_action(cx.listener(|this, _: &FileMetric, _, cx| this.metric(SizeMetric::FileCount,cx)))
            .child(self.render_toolbar(window.viewport_size().width < px(1000.),cx))
            .when(self.source_open, |el| el.child(self.render_source(cx)))
            .when_some(self.error.clone(), |el,error| el.child(h_flex().px_5().py_3().gap_3().bg(hex("#c45f5f").opacity(0.12)).flex_shrink_0()
                .child(Icon::new(IconName::TriangleAlert).small().text_color(hex("#df8888")))
                .child(div().flex_1().text_sm().child(error))
                .when(self.retryable, |el| el.child(Button::new("retry").small().label("Retry").on_click(cx.listener(|this, _, _, cx| {
                    if let Some(source) = this.requested_source.clone() { this.start(source,this.requested_reclone,cx); }
                }))))
                .child(Button::new("dismiss-error").small().ghost().icon(IconName::Close).on_click(cx.listener(|this, _, _, cx| { this.error = None; cx.notify(); })))))
            .when(busy && self.view.is_some(), |el| el.child(h_flex().h(px(32.)).px_6().gap_2().bg(p.accent.opacity(0.08)).text_xs().text_color(p.muted).flex_shrink_0()
                .child("Updating index · showing the last successful scan · navigation stays available")))
            .when_some(self.notice.clone(), |el,notice| el.child(h_flex().h(px(32.)).px_5().gap_3().bg(p.raised).text_xs().flex_shrink_0()
                .child(notice).child(div().flex_1()).child(Button::new("dismiss-notice").xsmall().ghost().icon(IconName::Close)
                    .on_click(cx.listener(|this, _, _, cx| { this.notice = None; cx.notify(); })))))
            .child(h_flex().flex_1().min_h_0().items_start().child(content)
                .when(self.filters_open, |el| el.child(self.render_filters(cx))))
            .when(self.warnings_open, |el| el.child(v_flex().id("warnings").h(px(180.)).overflow_y_scroll().p_4().gap_2().border_t_1().border_color(p.border).bg(p.panel)
                .child("Skipped files and unreadable entries (first 100)")
                .children(self.snapshot.iter().flat_map(|snapshot| snapshot.warnings.iter()).map(|warning| div().text_xs().text_color(p.muted).child(warning.clone())))))
            .child(self.render_status(cx))
    }
}

#[derive(Clone, Copy)]
struct Paint {
    bg: Hsla,
    panel: Hsla,
    raised: Hsla,
    border: Hsla,
    text: Hsla,
    muted: Hsla,
    accent: Hsla,
}
impl Paint {
    fn new(dark: bool) -> Self {
        let colors = if dark {
            [
                0x11161f, 0x161d28, 0x202a39, 0x2b3749, 0xe5ecf5, 0x94a3b8, 0x80b4ff,
            ]
        } else {
            [
                0xf6f8fc, 0xffffff, 0xedf1f7, 0xdce3ee, 0x182537, 0x617187, 0x316bd8,
            ]
        };
        Self {
            bg: rgb(colors[0]).into(),
            panel: rgb(colors[1]).into(),
            raised: rgb(colors[2]).into(),
            border: rgb(colors[3]).into(),
            text: rgb(colors[4]).into(),
            muted: rgb(colors[5]).into(),
            accent: rgb(colors[6]).into(),
        }
    }
}
fn hex(value: &str) -> Hsla {
    rgb(u32::from_str_radix(value.trim_start_matches('#'), 16).unwrap_or(0x8b949e)).into()
}
// Draw decoration inside the allocated cell instead of using layout padding/borders.
// Fixed padding otherwise gives narrow treemap cells an intrinsic minimum size.
fn treemap_tile_quad(bounds: Bounds<Pixels>, background: Hsla, border: Hsla) -> PaintQuad {
    let edge = bounds.size.width.min(bounds.size.height).max(px(0.));
    let face = bounds.inset(px(3.).min(edge / 4.));
    let radius = px(6.).min(face.size.width / 2.).min(face.size.height / 2.);
    let stroke = px(1.).min(radius);
    quad(face, radius, background, stroke, border, BorderStyle::Solid)
}
fn language_bar(
    languages: &[LanguageBreakdown],
    height: Pixels,
    background: Hsla,
) -> impl IntoElement {
    h_flex()
        .w_full()
        .h(height)
        .rounded_full()
        .overflow_hidden()
        .bg(background)
        .children(
            languages
                .iter()
                .enumerate()
                .filter(|(_, language)| language.percent > 0.)
                .map(|(i, language)| {
                    let tooltip = format!(
                        "{} {:.1}% · {} files · {} code lines",
                        language.language,
                        language.percent,
                        number(language.totals.files),
                        number(language.totals.code_loc)
                    );
                    div()
                        .id(("bar", i))
                        .h_full()
                        .w(relative(language.percent / 100.))
                        .flex_shrink_0()
                        .bg(hex(language.color.as_deref().unwrap_or("#8b949e")))
                        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
                }),
        )
}

pub fn apply_theme(dark: bool, window: Option<&mut Window>, cx: &mut App) {
    Theme::change(
        if dark {
            ThemeMode::Dark
        } else {
            ThemeMode::Light
        },
        window,
        cx,
    );
    let p = Paint::new(dark);
    let theme = Theme::global_mut(cx);
    theme.font_size = px(14.);
    theme.background = p.panel;
    theme.foreground = p.text;
    theme.border = p.border;
    theme.input = p.border;
    theme.muted = p.raised;
    theme.muted_foreground = p.muted;
    theme.accent = p.raised;
    theme.accent_foreground = p.text;
    theme.primary = p.accent;
    theme.primary_hover = p.accent.opacity(0.85);
    theme.primary_active = p.accent.opacity(0.75);
    theme.primary_foreground = if dark { p.bg } else { gpui::white() };
    theme.secondary = p.raised;
    theme.secondary_hover = p.border;
    theme.secondary_foreground = p.text;
    theme.ring = p.accent;
    theme.caret = p.accent;
    theme.selection = p.accent.opacity(0.25);
    theme.popover = p.raised;
    theme.popover_foreground = p.text;
    theme.slider_bar = p.border;
    theme.slider_thumb = p.accent;
}

#[cfg(test)]
mod tests {
    use super::*;
    use code_explorer_core::{DirectoryNode, ScanOutcome, ScanProgress};
    use core::prelude::v1::test;
    fn test_window(cx: &mut TestAppContext) -> WindowHandle<CodeExplorer> {
        cx.update(|cx| {
            gpui_component::init(cx);
            apply_theme(true, None, cx);
        });
        cx.add_window(|window, cx| {
            CodeExplorer::new(
                Arc::new(LanguageRegistry::bundled().unwrap()),
                Preferences::default(),
                None,
                window,
                cx,
            )
        })
    }
    fn empty_snapshot() -> Arc<Snapshot> {
        Arc::new(Snapshot::new(ScanOutcome {
            root: DirectoryNode::new("/fixture".into(), std::path::Path::new("/fixture")),
            progress: ScanProgress::default(),
            warnings: Vec::new(),
        }))
    }
    #[gpui::test]
    fn narrow_treemap_tiles_stay_inside_their_cells(cx: &mut TestAppContext) {
        let handle = test_window(cx);
        let mut visual = VisualTestContext::from_window(handle.into(), cx);
        let snapshot = empty_snapshot();
        for (width, height, fraction) in [
            (760., 600., 0.02),
            (1380., 900., 0.02),
            (900., 700., 0.002),
            (760., 600., 0.0001),
        ] {
            let mut view = ViewData::prepare(
                snapshot.clone(),
                snapshot.root.path.clone(),
                SizeMetric::TotalLoc,
                24,
                String::new(),
                Sort::Size,
            );
            let major = 1. - fraction;
            view.tiles = [
                (0., 0., major, major),
                (major, 0., fraction, 1.),
                (0., major, major, fraction),
            ]
            .into_iter()
            .enumerate()
            .map(
                |(i, (x, y, width, height))| code_explorer_core::treemap::TreemapRect {
                    id: i.to_string(),
                    label: "tile".into(),
                    x,
                    y,
                    width,
                    height,
                    value: 1,
                    color: "#dea584".into(),
                    path: format!("/fixture/{i}"),
                    tooltip: "tile".into(),
                },
            )
            .collect();
            handle
                .update(&mut visual, |this, _, cx| {
                    this.view = Some(Arc::new(view));
                    this.pane = Pane::Map;
                    this.source_open = false;
                    cx.notify();
                })
                .unwrap();
            visual.simulate_resize(size(px(width), px(height)));
            visual.update(|window, cx| {
                let _ = window.draw(cx);
            });
            let viewport = visual.debug_bounds("treemap-viewport").unwrap();
            for (cell, face) in [
                ("treemap-cell-1", "treemap-face-1"),
                ("treemap-cell-2", "treemap-face-2"),
            ] {
                let cell = visual.debug_bounds(cell).unwrap();
                let face = visual.debug_bounds(face).unwrap();
                for boundary in [cell, viewport] {
                    assert!(
                        face.left() >= boundary.left() - px(0.1),
                        "{face:?} extends left of {boundary:?}"
                    );
                    assert!(
                        face.top() >= boundary.top() - px(0.1),
                        "{face:?} extends above {boundary:?}"
                    );
                    assert!(
                        face.right() <= boundary.right() + px(0.1),
                        "{face:?} extends right of {boundary:?}"
                    );
                    assert!(
                        face.bottom() <= boundary.bottom() + px(0.1),
                        "{face:?} extends below {boundary:?}"
                    );
                }
            }
            if fraction == 0.02 {
                let face = visual.debug_bounds("treemap-face-1").unwrap();
                visual.simulate_mouse_move(face.center(), None, Modifiers::default());
                handle
                    .read_with(&visual, |this, _| {
                        assert_eq!(
                            this.hovered.as_deref(),
                            Some(std::path::Path::new("/fixture/1"))
                        )
                    })
                    .unwrap();
            }
        }
    }
    #[test]
    fn treemap_decoration_fits_subpixel_cells() {
        for (width, height) in [
            (100., 200.),
            (14., 200.),
            (200., 2.),
            (0.1, 200.),
            (200., 0.1),
            (0., 0.),
        ] {
            let cell = Bounds::new(point(px(10.), px(20.)), size(px(width), px(height)));
            let decoration = treemap_tile_quad(cell, gpui::black(), gpui::white());
            assert!(
                decoration.bounds.size.width >= px(0.) && decoration.bounds.size.height >= px(0.)
            );
            assert!(
                decoration.bounds.left() >= cell.left() && decoration.bounds.top() >= cell.top()
            );
            assert!(
                decoration.bounds.right() <= cell.right()
                    && decoration.bounds.bottom() <= cell.bottom()
            );
            assert!(decoration.border_widths.left * 2. <= decoration.bounds.size.width);
            assert!(decoration.border_widths.top * 2. <= decoration.bounds.size.height);
        }
    }
    #[gpui::test]
    fn cancelling_retains_the_last_snapshot_and_visible_view(cx: &mut TestAppContext) {
        let window = test_window(cx);
        window
            .update(cx, |this, _, cx| {
                let snapshot = empty_snapshot();
                let view = Arc::new(ViewData::prepare(
                    snapshot.clone(),
                    snapshot.root.path.clone(),
                    SizeMetric::TotalLoc,
                    24,
                    String::new(),
                    Sort::Size,
                ));
                this.snapshot = Some(snapshot.clone());
                this.view = Some(view.clone());
                this.jobs
                    .start(Source::Folder("/missing".into()), Default::default(), false);
                this.cancel(cx);
                assert!(this.jobs.active.is_none());
                assert!(Arc::ptr_eq(this.snapshot.as_ref().unwrap(), &snapshot));
                assert!(Arc::ptr_eq(this.view.as_ref().unwrap(), &view));
                assert!(this.notice.as_ref().unwrap().contains("Cancelled"));
            })
            .unwrap();
    }
    #[gpui::test]
    fn starting_a_scan_keeps_the_previous_results_visible(cx: &mut TestAppContext) {
        let window = test_window(cx);
        window
            .update(cx, |this, _, cx| {
                let snapshot = empty_snapshot();
                let view = Arc::new(ViewData::prepare(
                    snapshot.clone(),
                    snapshot.root.path.clone(),
                    SizeMetric::TotalLoc,
                    24,
                    String::new(),
                    Sort::Size,
                ));
                this.snapshot = Some(snapshot.clone());
                this.view = Some(view.clone());
                this.start(Source::Folder("/missing-test-source".into()), false, cx);
                assert!(this.jobs.active.is_some());
                assert!(Arc::ptr_eq(this.snapshot.as_ref().unwrap(), &snapshot));
                assert!(Arc::ptr_eq(this.view.as_ref().unwrap(), &view));
                this.cancel(cx);
            })
            .unwrap();
    }
    #[gpui::test]
    fn invalid_filters_leave_the_applied_filters_and_scan_untouched(cx: &mut TestAppContext) {
        let window = test_window(cx);
        window
            .update(cx, |this, window, cx| {
                this.filter_inputs[5]
                    .update(cx, |input, cx| input.set_value("not a number", window, cx));
                this.apply_filters(cx);
                assert!(this.error.as_ref().unwrap().contains("Maximum depth"));
                assert!(this.jobs.active.is_none());
                assert!(this.prefs.filters.max_depth.is_empty());
            })
            .unwrap();
    }
    #[gpui::test]
    fn changing_metric_prepares_a_view_without_starting_a_scan(cx: &mut TestAppContext) {
        let window = test_window(cx);
        window
            .update(cx, |this, _, cx| {
                let snapshot = empty_snapshot();
                this.snapshot = Some(snapshot.clone());
                this.metric(SizeMetric::CodeLoc, cx);
                this.metric(SizeMetric::FileCount, cx);
                assert_eq!(this.prefs.metric, SizeMetric::FileCount);
                assert!(this.jobs.active.is_none());
                assert!(this.view_loading);
                assert!(Arc::ptr_eq(this.snapshot.as_ref().unwrap(), &snapshot));
            })
            .unwrap();
        cx.run_until_parked();
        window
            .read_with(cx, |this, _| {
                assert_eq!(this.view.as_ref().unwrap().metric, SizeMetric::FileCount);
                assert!(!this.view_loading);
            })
            .unwrap();
    }
}
