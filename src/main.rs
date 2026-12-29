mod explorer;
mod file_actions;
mod folder_icon;
mod images;
mod menu;
mod playback;
mod render_image;
mod settings;
mod settings_view;
mod text_input;
mod theme;
mod thumbnails;
mod video_playback;
mod video_surface;
mod viewer;
mod window_frame;
mod workspace_view;

use std::path::PathBuf;

use clap::Parser;
use deltaflens_core::platform;
use eyre::Result;
use futures::StreamExt as _;
use gpui::{
    App, Bounds, KeyBinding, TitlebarOptions, WindowBackgroundAppearance, WindowBounds,
    WindowDecorations, WindowHandle, WindowOptions, actions, prelude::*, px, size,
};
use tracing_subscriber::EnvFilter;

use crate::workspace_view::{
    ActivateNextTab, ActivatePreviousTab, CloseTab, DecreasePlaybackSpeed, FocusPaneDown,
    FocusPaneLeft, FocusPaneRight, FocusPaneUp, GoBack, GoForward, GoUp, IncreasePlaybackSpeed,
    LayoutExplorerAndViewer, LayoutGrid, LayoutSingle, LayoutThreeColumns, LayoutTwoColumns,
    NewTab, NextImage, Open, OpenSettings, PreviousImage, ReopenClosedTab, ResetPlaybackSpeed,
    ResetView, SeekBackward, SeekForward, SplitDown, SplitRight, StepFrameForward, SwapPaneDown,
    SwapPaneLeft, SwapPaneRight, SwapPaneUp, ToggleDestination, ToggleHorizontalTabs, ToggleMute,
    TogglePlayback, ToggleVerticalTabs, VolumeDown, VolumeUp, WorkspaceView,
};

actions!(deltaflens, [Quit]);

/// A fast, split-pane image explorer and viewer.
#[derive(Debug, Parser)]
#[command(version, about)]
struct Args {
    /// Image, video or folder to open. Kept for compatibility; positional
    /// paths work the same way.
    #[arg(long, value_name = "PATH")]
    open: Vec<PathBuf>,

    /// Images, videos or folders to open. Without any, the last session is
    /// restored, or else the working directory is opened. If deltaflens is
    /// running, they are opened there instead.
    #[arg(value_name = "PATH")]
    paths: Vec<PathBuf>,
}

impl Args {
    fn into_paths(mut self) -> Vec<PathBuf> {
        self.open.extend(self.paths);
        self.open
    }
}

fn main() -> Result<()> {
    let args = Args::parse();
    color_eyre::install()?;
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    platform::return_large_allocations_to_the_system();
    // Relative paths would mean another folder to a running instance.
    let paths: Vec<PathBuf> = args
        .into_paths()
        .into_iter()
        .map(|path| std::path::absolute(&path).unwrap_or(path))
        .collect();
    let Start::Own(listener) = claim_instance(&paths) else {
        return Ok(());
    };

    gpui_platform::application().run(move |cx: &mut App| {
        cx.on_action(|_: &Quit, cx| cx.quit());
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.quit();
            }
        })
        .detach();
        cx.bind_keys(key_bindings());

        let options = WindowOptions {
            titlebar: Some(TitlebarOptions {
                title: Some(workspace_view::APP_NAME.into()),
                ..Default::default()
            }),
            window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                None,
                size(px(1280.), px(800.)),
                cx,
            ))),
            // Draw the frame in the app, so that the tab bars at the top work as
            // the title bar. The compositor may still draw it instead.
            window_decorations: Some(WindowDecorations::Client),
            // The margin around the window that holds the shadow must be
            // see-through. On X11 an opaque window paints it black.
            window_background: WindowBackgroundAppearance::Transparent,
            app_id: Some(workspace_view::APP_NAME.into()),
            ..Default::default()
        };
        let open_window = cx.open_window(options, |window, cx| {
            cx.new(|cx| {
                let mut view = WorkspaceView::new(window, cx);
                let restored = view.restore_session(window, cx);
                if !paths.is_empty() {
                    for path in paths {
                        view.open_path(path, window, cx);
                    }
                } else if !restored {
                    // A new session starts in the working directory.
                    if let Some(dir) = workspace_view::default_dir() {
                        view.open_path(dir, window, cx);
                    } else {
                        tracing::error!("no folder to open: the working directory is unknown");
                    }
                }
                view
            })
        });
        cx.spawn(async move |cx| match open_window.await {
            Ok(window) => {
                if let Some(listener) = listener {
                    cx.update(|cx| open_handed_over_paths(listener, window, cx));
                }
            }
            Err(error) => {
                tracing::error!("failed to open window: {error:#}");
                cx.update(|cx| cx.quit());
            }
        })
        .detach();
    });

    Ok(())
}

/// The key bindings of the application. Those of text fields come last, so
/// that they win over the others while a text field has focus.
fn key_bindings() -> Vec<KeyBinding> {
    let mut bindings = vec![
        KeyBinding::new("ctrl-o", Open, None),
        KeyBinding::new("ctrl-n", NewTab, None),
        KeyBinding::new("ctrl-w", CloseTab, None),
        KeyBinding::new("ctrl-shift-t", ReopenClosedTab, None),
        KeyBinding::new("ctrl-tab", ActivateNextTab, None),
        KeyBinding::new("ctrl-shift-tab", ActivatePreviousTab, None),
        KeyBinding::new("ctrl-q", Quit, None),
        KeyBinding::new("ctrl-0", ResetView, None),
        KeyBinding::new("left", PreviousImage, None),
        KeyBinding::new("right", NextImage, None),
        KeyBinding::new("alt-left", GoBack, None),
        KeyBinding::new("alt-right", GoForward, None),
        KeyBinding::new("alt-up", GoUp, None),
        KeyBinding::new("ctrl-k right", SplitRight, None),
        KeyBinding::new("ctrl-k down", SplitDown, None),
        KeyBinding::new("ctrl-alt-left", FocusPaneLeft, None),
        KeyBinding::new("ctrl-alt-right", FocusPaneRight, None),
        KeyBinding::new("ctrl-alt-up", FocusPaneUp, None),
        KeyBinding::new("ctrl-alt-down", FocusPaneDown, None),
        KeyBinding::new("ctrl-alt-shift-left", SwapPaneLeft, None),
        KeyBinding::new("ctrl-alt-shift-right", SwapPaneRight, None),
        KeyBinding::new("ctrl-alt-shift-up", SwapPaneUp, None),
        KeyBinding::new("ctrl-alt-shift-down", SwapPaneDown, None),
        KeyBinding::new("ctrl-k 1", LayoutSingle, None),
        KeyBinding::new("ctrl-k 2", LayoutTwoColumns, None),
        KeyBinding::new("ctrl-k 3", LayoutThreeColumns, None),
        KeyBinding::new("ctrl-k 4", LayoutGrid, None),
        KeyBinding::new("ctrl-k 5", LayoutExplorerAndViewer, None),
        KeyBinding::new("ctrl-k a", ToggleDestination, None),
        KeyBinding::new("ctrl-k v", ToggleVerticalTabs, None),
        KeyBinding::new("ctrl-k h", ToggleHorizontalTabs, None),
        KeyBinding::new("ctrl-,", OpenSettings, None),
        KeyBinding::new("space", TogglePlayback, None),
        KeyBinding::new("[", DecreasePlaybackSpeed, None),
        KeyBinding::new("]", IncreasePlaybackSpeed, None),
        KeyBinding::new("backspace", ResetPlaybackSpeed, None),
        KeyBinding::new("shift-left", SeekBackward, None),
        KeyBinding::new("shift-right", SeekForward, None),
        KeyBinding::new(".", StepFrameForward, None),
        KeyBinding::new("m", ToggleMute, None),
        KeyBinding::new("up", VolumeUp, None),
        KeyBinding::new("down", VolumeDown, None),
    ];
    bindings.extend(text_input::key_bindings());
    bindings
}

/// What this start does.
enum Start {
    /// It handed its paths to a running instance, and exits.
    HandedOver,
    /// It runs, listening for later starts unless that cannot be set up.
    Own(Option<platform::InstanceListener>),
}

/// Hands `paths` to a running instance, if there is one.
fn claim_instance(paths: &[PathBuf]) -> Start {
    let Some(socket) = platform::instance_socket() else {
        return Start::Own(None);
    };
    match platform::claim(&socket, paths) {
        Ok(platform::Claim::HandedOver) => Start::HandedOver,
        Ok(platform::Claim::Listening(listener)) => Start::Own(Some(listener)),
        Err(error) => {
            tracing::warn!("later starts open new windows: {error:#}");
            Start::Own(None)
        }
    }
}

/// Opens the paths that later starts hand over, in new tabs of the focused
/// pane, and brings the window to the front.
fn open_handed_over_paths(
    listener: platform::InstanceListener,
    window: WindowHandle<WorkspaceView>,
    cx: &mut App,
) {
    let (sender, mut receiver) = futures::channel::mpsc::unbounded();
    // Waiting for a connection blocks, so it has a thread of its own.
    std::thread::spawn(move || {
        loop {
            match listener.accept() {
                Ok(paths) => {
                    if sender.unbounded_send(paths).is_err() {
                        break;
                    }
                }
                Err(error) => tracing::warn!("failed to receive paths to open: {error:#}"),
            }
        }
    });
    cx.spawn(async move |cx| {
        while let Some(paths) = receiver.next().await {
            let opened = window.update(cx, |view, window, cx| {
                for path in paths {
                    view.open_path(path, window, cx);
                }
                window.activate_window();
            });
            if opened.is_err() {
                break;
            }
        }
    })
    .detach();
}

#[cfg(test)]
mod tests {
    use clap::CommandFactory;

    use super::*;

    #[test]
    fn args_are_well_formed() {
        Args::command().debug_assert();
    }

    #[test]
    fn open_takes_a_path() {
        let args = Args::try_parse_from(["deltaflens", "--open", "a b.png"]).unwrap();
        assert_eq!(args.into_paths(), vec![PathBuf::from("a b.png")]);
    }

    #[test]
    fn open_is_optional() {
        let args = Args::try_parse_from(["deltaflens"]).unwrap();
        assert_eq!(args.into_paths(), Vec::<PathBuf>::new());
    }

    #[test]
    fn open_without_path_fails() {
        assert!(Args::try_parse_from(["deltaflens", "--open"]).is_err());
    }

    #[test]
    fn positional_paths_are_accepted() {
        let single = Args::try_parse_from(["deltaflens", "a.png"]).unwrap();
        assert_eq!(single.into_paths(), vec![PathBuf::from("a.png")]);

        let multiple = Args::try_parse_from(["deltaflens", "a.png", "b.jxl"]).unwrap();
        assert_eq!(
            multiple.into_paths(),
            vec![PathBuf::from("a.png"), PathBuf::from("b.jxl")]
        );
    }

    #[test]
    fn open_and_positional_paths_can_be_combined() {
        let args = Args::try_parse_from(["deltaflens", "--open", "a.png", "b.jxl"]).unwrap();
        assert_eq!(
            args.into_paths(),
            vec![PathBuf::from("a.png"), PathBuf::from("b.jxl")]
        );
    }

    #[test]
    fn double_dash_handles_empty_and_dash_prefixed_paths() {
        let empty = Args::try_parse_from(["deltaflens", "--"]).unwrap();
        assert_eq!(empty.into_paths(), Vec::<PathBuf>::new());

        let dash_prefixed = Args::try_parse_from(["deltaflens", "--", "-a.png"]).unwrap();
        assert_eq!(dash_prefixed.into_paths(), vec![PathBuf::from("-a.png")]);

        let multiple = Args::try_parse_from(["deltaflens", "--", "a b.png", "c.jxl"]).unwrap();
        assert_eq!(
            multiple.into_paths(),
            vec![PathBuf::from("a b.png"), PathBuf::from("c.jxl")]
        );
    }

    /// The actions that `keystroke` dispatches where the focused element is
    /// in `contexts`, as gpui matches them.
    fn bound_to(keystroke: &'static str, contexts: &[&str]) -> Vec<Box<dyn gpui::Action>> {
        let keymap = gpui::Keymap::new(key_bindings());
        let contexts: Vec<_> = contexts
            .iter()
            .map(|context| gpui::KeyContext::parse(context).unwrap())
            .collect();
        let (bindings, _) =
            keymap.bindings_for_input(&[gpui::Keystroke::parse(keystroke).unwrap()], &contexts);
        bindings
            .iter()
            .map(|binding| binding.action().boxed_clone())
            .collect()
    }

    #[test]
    fn space_toggles_playback() {
        let actions = bound_to("space", &[]);
        assert_eq!(actions.len(), 1);
        assert!(actions[0].partial_eq(&TogglePlayback));
    }

    #[test]
    fn space_is_typed_in_text_fields() {
        // No action, so that the text field gets the character.
        assert!(bound_to("space", &["TextInput"]).is_empty());
    }

    #[test]
    fn brackets_and_backspace_change_the_playback_speed() {
        let decrease = bound_to("[", &[]);
        assert_eq!(decrease.len(), 1);
        assert!(decrease[0].partial_eq(&DecreasePlaybackSpeed));
        let increase = bound_to("]", &[]);
        assert_eq!(increase.len(), 1);
        assert!(increase[0].partial_eq(&IncreasePlaybackSpeed));
        let reset = bound_to("backspace", &[]);
        assert_eq!(reset.len(), 1);
        assert!(reset[0].partial_eq(&ResetPlaybackSpeed));
    }

    #[test]
    fn brackets_are_typed_in_text_fields() {
        assert!(bound_to("[", &["TextInput"]).is_empty());
        assert!(bound_to("]", &["TextInput"]).is_empty());
    }

    #[test]
    fn shift_arrows_seek_and_period_steps_a_frame() {
        let backward = bound_to("shift-left", &[]);
        assert_eq!(backward.len(), 1);
        assert!(backward[0].partial_eq(&SeekBackward));
        let forward = bound_to("shift-right", &[]);
        assert_eq!(forward.len(), 1);
        assert!(forward[0].partial_eq(&SeekForward));
        let step = bound_to(".", &[]);
        assert_eq!(step.len(), 1);
        assert!(step[0].partial_eq(&StepFrameForward));
    }

    #[test]
    fn shift_arrows_select_in_text_fields() {
        // The first is the one dispatched.
        let left = bound_to("shift-left", &["TextInput"]);
        assert!(left[0].partial_eq(&text_input::SelectLeft));
        let right = bound_to("shift-right", &["TextInput"]);
        assert!(right[0].partial_eq(&text_input::SelectRight));
    }

    #[test]
    fn period_is_typed_in_text_fields() {
        // So that speeds such as 1.5 can be typed.
        assert!(bound_to(".", &["TextInput"]).is_empty());
    }

    #[test]
    fn m_mutes_and_up_and_down_change_the_volume() {
        let mute = bound_to("m", &[]);
        assert_eq!(mute.len(), 1);
        assert!(mute[0].partial_eq(&ToggleMute));
        let up = bound_to("up", &[]);
        assert_eq!(up.len(), 1);
        assert!(up[0].partial_eq(&VolumeUp));
        let down = bound_to("down", &[]);
        assert_eq!(down.len(), 1);
        assert!(down[0].partial_eq(&VolumeDown));
    }

    #[test]
    fn m_is_typed_and_up_and_down_do_nothing_in_text_fields() {
        for keystroke in ["m", "up", "down"] {
            assert!(
                bound_to(keystroke, &["TextInput"]).is_empty(),
                "{keystroke}"
            );
        }
    }

    #[test]
    fn backspace_and_escape_edit_text_fields() {
        // The first is the one dispatched.
        let backspace = bound_to("backspace", &["TextInput"]);
        assert!(backspace[0].partial_eq(&text_input::Backspace));
        let escape = bound_to("escape", &["TextInput"]);
        assert_eq!(escape.len(), 1);
        assert!(escape[0].partial_eq(&text_input::Cancel));
    }
}
