mod jobs;
mod model;
mod ui;

use code_explorer_core::LanguageRegistry;
use gpui::{prelude::*, *};
use gpui_component::Root;
use gpui_component_assets::Assets;
use std::sync::Arc;
use ui::{
    ActivateSelection, Cancel, CodeExplorer, CodeMetric, FileMetric, Find, NextRow, OpenFolder,
    PreviousRow, Refresh, TotalMetric, Up,
};

fn main() -> anyhow::Result<()> {
    let registry = Arc::new(LanguageRegistry::bundled()?);
    let preferences = model::Preferences::load();
    let source = std::env::args()
        .nth(1)
        .map(|argument| model::Source::parse(&argument));
    Application::new()
        .with_assets(Assets)
        .run(move |cx: &mut App| {
            gpui_component::init(cx);
            ui::apply_theme(preferences.dark, None, cx);
            cx.bind_keys([
                KeyBinding::new("ctrl-o", OpenFolder, None),
                KeyBinding::new("ctrl-f", Find, None),
                KeyBinding::new("ctrl-r", Refresh, None),
                KeyBinding::new("alt-left", Up, None),
                KeyBinding::new("escape", Cancel, Some("CodeExplorer")),
                KeyBinding::new("down", NextRow, Some("CodeExplorer && !Input")),
                KeyBinding::new("up", PreviousRow, Some("CodeExplorer && !Input")),
                KeyBinding::new("enter", ActivateSelection, Some("CodeExplorer && !Input")),
                KeyBinding::new("backspace", Up, Some("CodeExplorer && !Input")),
                KeyBinding::new("1", TotalMetric, Some("CodeExplorer && !Input")),
                KeyBinding::new("2", CodeMetric, Some("CodeExplorer && !Input")),
                KeyBinding::new("3", FileMetric, Some("CodeExplorer && !Input")),
                #[cfg(target_os = "macos")]
                KeyBinding::new("cmd-o", OpenFolder, None),
                #[cfg(target_os = "macos")]
                KeyBinding::new("cmd-f", Find, None),
                #[cfg(target_os = "macos")]
                KeyBinding::new("cmd-r", Refresh, None),
            ]);
            cx.on_window_closed(|cx| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            let bounds = Bounds::centered(None, size(px(1380.), px(900.)), cx);
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    window_min_size: Some(size(px(760.), px(600.))),
                    titlebar: Some(TitlebarOptions {
                        title: Some("Code Explorer".into()),
                        ..Default::default()
                    }),
                    app_id: Some("dev.code-explorer".into()),
                    ..Default::default()
                },
                move |window, cx| {
                    let view =
                        cx.new(|cx| CodeExplorer::new(registry, preferences, source, window, cx));
                    cx.new(|cx| Root::new(view, window, cx))
                },
            )
            .expect("failed to open the Code Explorer window");
            cx.activate(true);
        });
    Ok(())
}
