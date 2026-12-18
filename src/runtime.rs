//! The bounded message channel and worker tasks the event loop drains.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, SyncSender, TrySendError, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crossterm::event::KeyEvent;

use crate::fonts::apply::SessionState;
use crate::fonts::scan::FontEntry;
use crate::library::{self, ThemeLibraryData};
use crate::model::app_theme::AppTheme;
use crate::model::colors::TerminalColors;
use crate::model::font_slot::FontSlot;
use crate::paths::Paths;
use crate::persist::backup::make_backup;
use crate::persist::colors_io::{read_colors, write_colors};
use crate::persist::theme_io::{read_app_theme, write_app_theme};

/// How long [`crate::app::App`] blocks waiting for input before ticking.
pub const TICK: Duration = Duration::from_millis(250);

/// Capacity of the bounded channel shared by input, workers and the loop.
const CHANNEL_CAPACITY: usize = 256;

/// Identifies the screen instance that owns a worker task.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ScreenId(pub u64);

impl ScreenId {
    /// Tasks owned by the application itself rather than a screen instance.
    pub const APP: Self = Self(0);
}

/// Monotonic identifier assigned to each spawned task.
pub type JobId = u64;

/// Cooperative cancellation flag shared with a worker task.
#[derive(Clone, Debug, Default)]
pub struct CancelToken {
    flag: Arc<AtomicBool>,
}

impl CancelToken {
    /// Build a fresh, uncancelled token.
    pub fn new() -> Self {
        Self::default()
    }

    /// Ask the task to stop as soon as it checks the token.
    pub fn cancel(&self) {
        self.flag.store(true, Ordering::Relaxed);
    }

    /// Whether cancellation was requested.
    pub fn is_cancelled(&self) -> bool {
        self.flag.load(Ordering::Relaxed)
    }
}

/// Result of loading the active theme for the landing menu.
#[derive(Clone, Debug)]
pub struct MainMenuData {
    pub colors: TerminalColors,
    pub active_label: String,
}

/// Data the terminal colour editor needs after reading its active theme.
#[derive(Clone, Debug)]
pub struct TerminalLoadData {
    pub target: Option<PathBuf>,
    pub base: TerminalColors,
    pub error: Option<String>,
}

/// Where an editor load should read its theme from.
#[derive(Clone, Debug)]
pub enum TerminalLoadSource {
    /// Resolve the active `colors.properties` link.
    Initial,
    /// Read the editor's explicit target (or defaults when unset).
    Explicit(Option<PathBuf>),
}

/// Whether a terminal-theme save is updating the active theme or creating a
/// new custom theme.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum TerminalSaveMode {
    Existing,
    New,
}

/// The next step or completion of an asynchronous terminal-theme save.
#[derive(Clone, Debug)]
pub enum TerminalSaveStep {
    NeedsOverwrite {
        target: PathBuf,
        colors: TerminalColors,
    },
    NeedsBackup {
        target: PathBuf,
        colors: TerminalColors,
    },
    Saved {
        target: PathBuf,
        colors: TerminalColors,
        name: String,
    },
}

/// The next step or completion of an asynchronous app-theme save.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum AppThemeSaveStep {
    NeedsBackup,
    Saved,
}

/// Outcome of renaming a theme, including a fresh library snapshot.
#[derive(Clone, Debug)]
pub struct ThemeRenameOutcome {
    pub renamed: PathBuf,
    pub library: ThemeLibraryData,
    pub link_error: Option<String>,
}

/// Everything that can change the app: input, a clock tick, or a worker result.
pub enum Msg {
    Tick(Instant),
    Key(KeyEvent),
    Resize(u16, u16),
    /// Direct UI message retained for tests and non-worker callers.
    Reloaded(bool),
    /// Direct UI message retained for tests and non-worker callers.
    PromptCaptured(Vec<String>),
    /// Direct UI message retained for tests and non-worker callers.
    FontsScanned(std::io::Result<Vec<FontEntry>>),
    /// Completed worker task routed to its owning screen.
    TaskResult {
        owner: ScreenId,
        job: JobId,
        result: JobResult,
    },
    /// Coalesced progress update from a worker task.
    TaskProgress {
        owner: ScreenId,
        job: JobId,
        name: String,
        received: u64,
        total: Option<u64>,
    },
    /// The terminal input reader stopped (for example after a read error).
    InputClosed,
}

/// Work requested by a screen and executed off the input/render loop.
pub enum Task {
    Reload,
    CapturePrompt,
    LoadMainMenu {
        paths: Paths,
    },
    LoadThemes {
        paths: Paths,
        seed: bool,
    },
    ApplyTheme {
        colors_properties: PathBuf,
        theme: PathBuf,
        label: String,
    },
    DeleteTheme {
        paths: Paths,
        path: PathBuf,
        name: String,
    },
    RenameTheme {
        paths: Paths,
        path: PathBuf,
        new_name: String,
        retarget: Option<PathBuf>,
    },
    ScanFonts {
        paths: Paths,
    },
    InitFontsSession {
        paths: Paths,
    },
    PreviewFont {
        paths: Paths,
        src: PathBuf,
        slot: FontSlot,
        name: String,
        session: Arc<Mutex<SessionState>>,
    },
    RestoreFont {
        paths: Paths,
        session: Arc<Mutex<SessionState>>,
    },
    CheckImportTarget {
        dest: PathBuf,
    },
    ImportFont {
        paths: Paths,
        src: PathBuf,
        mode: String,
    },
    Download {
        paths: Paths,
        name: String,
        url: String,
    },
    LoadTerminalEditor {
        paths: Paths,
        source: TerminalLoadSource,
    },
    SaveTerminalTheme {
        paths: Paths,
        target: PathBuf,
        colors: TerminalColors,
        mode: TerminalSaveMode,
        backup: Option<bool>,
        overwrite: Option<bool>,
    },
    LoadAppTheme {
        paths: Paths,
    },
    SaveAppTheme {
        paths: Paths,
        values: AppTheme,
        backup: Option<bool>,
    },
}

/// Typed result of a [`Task`].
pub enum JobResult {
    Reloaded(bool),
    PromptCaptured(Vec<String>),
    MainMenuLoaded(MainMenuData),
    ThemesLoaded(ThemeLibraryData),
    ThemeApplied {
        path: PathBuf,
        label: String,
        active: Result<Option<PathBuf>, String>,
    },
    ThemeDeleted(Result<(String, ThemeLibraryData), String>),
    ThemeRenamed(Result<ThemeRenameOutcome, String>),
    FontsScanned(std::io::Result<Vec<FontEntry>>),
    FontsSessionCreated(Result<SessionState, String>),
    FontPreviewed {
        name: String,
        result: Result<(), String>,
    },
    FontRestored(Result<bool, String>),
    ImportTargetChecked {
        exists: bool,
    },
    FontImported(Result<PathBuf, String>),
    DownloadProgress {
        name: String,
        received: u64,
        total: Option<u64>,
    },
    Downloaded(Result<PathBuf, String>),
    TerminalLoaded(TerminalLoadData),
    TerminalSaved(Result<TerminalSaveStep, String>),
    AppThemeLoaded(Result<AppTheme, String>),
    AppThemeSaved(Result<AppThemeSaveStep, String>),
}

/// A bounded channel workers post [`Msg`]s into.
pub struct Runtime {
    rx: Receiver<Msg>,
    tx: SyncSender<Msg>,
}

impl Runtime {
    /// Build an empty runtime with no jobs in flight.
    pub fn new() -> Self {
        let (tx, rx) = sync_channel(CHANNEL_CAPACITY);
        Self { rx, tx }
    }

    /// A bounded sender for the input thread or a worker.
    pub fn sender(&self) -> SyncSender<Msg> {
        self.tx.clone()
    }

    /// Every message that has arrived since the last drain.
    pub fn drain(&self) -> Vec<Msg> {
        self.rx.try_iter().collect()
    }

    /// Wait up to `timeout` for the next input or worker message.
    pub fn recv_timeout(&self, timeout: Duration) -> Result<Msg, RecvTimeoutError> {
        self.rx.recv_timeout(timeout)
    }
}

impl Default for Runtime {
    fn default() -> Self {
        Self::new()
    }
}

/// Spawn `task` on a worker thread, reporting its result with `owner` and
/// `job`. Progress notifications are coalesced with `try_send` so a slow
/// screen never blocks the worker or grows an unbounded queue.
pub fn spawn_task(
    tx: SyncSender<Msg>,
    owner: ScreenId,
    job: JobId,
    cancel: CancelToken,
    task: Task,
) {
    std::thread::spawn(move || {
        if cancel.is_cancelled() {
            return;
        }
        let result = run_task(&tx, owner, job, &cancel, task);
        if !cancel.is_cancelled() {
            let _ = tx.send(Msg::TaskResult { owner, job, result });
        }
    });
}

fn run_task(
    tx: &SyncSender<Msg>,
    owner: ScreenId,
    job: JobId,
    cancel: &CancelToken,
    task: Task,
) -> JobResult {
    match task {
        Task::Reload => JobResult::Reloaded(library::reload_termux()),
        Task::CapturePrompt => {
            JobResult::PromptCaptured(crate::fonts::prompt::capture_prompt_lines(None))
        }
        Task::LoadMainMenu { paths } => JobResult::MainMenuLoaded(MainMenuData {
            colors: library::active_colors(&paths),
            active_label: library::active_theme_name(&paths),
        }),
        Task::LoadThemes { paths, seed } => {
            JobResult::ThemesLoaded(library::load_theme_library(&paths, seed))
        }
        Task::ApplyTheme {
            colors_properties,
            theme,
            label,
        } => {
            let active = library::apply_theme(&theme, &colors_properties)
                .map(|()| std::fs::canonicalize(&theme).ok())
                .map_err(|error| error.to_string());
            JobResult::ThemeApplied {
                path: theme,
                label,
                active,
            }
        }
        Task::DeleteTheme { paths, path, name } => {
            let result = library::delete_theme(&path)
                .map_err(|error| error.to_string())
                .map(|()| (name, library::load_theme_library(&paths, false)));
            JobResult::ThemeDeleted(result)
        }
        Task::RenameTheme {
            paths,
            path,
            new_name,
            retarget,
        } => {
            let result = library::rename_theme(&path, &new_name)
                .map_err(|error| error.to_string())
                .map(|renamed| {
                    let link_error = retarget.and_then(|colors_properties| {
                        library::apply_theme(&renamed, &colors_properties)
                            .err()
                            .map(|error| error.to_string())
                    });
                    ThemeRenameOutcome {
                        renamed,
                        library: library::load_theme_library(&paths, false),
                        link_error,
                    }
                });
            JobResult::ThemeRenamed(result)
        }
        Task::ScanFonts { paths } => {
            JobResult::FontsScanned(crate::fonts::scan::list_library(&paths))
        }
        Task::InitFontsSession { paths } => {
            JobResult::FontsSessionCreated(Ok(crate::fonts::apply::new_session_state(&paths)))
        }
        Task::PreviewFont {
            paths,
            src,
            slot,
            name,
            session,
        } => {
            let result = session
                .lock()
                .map_err(|_| "font session lock poisoned".to_owned())
                .and_then(|mut state| {
                    crate::fonts::apply::preview_font(&paths, &src, slot, &mut state)
                        .map(|_| ())
                        .map_err(|error| error.to_string())
                });
            JobResult::FontPreviewed { name, result }
        }
        Task::RestoreFont { paths, session } => {
            let result = session
                .lock()
                .map_err(|_| "font session lock poisoned".to_owned())
                .and_then(|mut state| {
                    crate::fonts::apply::restore_original(&paths, &mut state)
                        .map_err(|error| error.to_string())
                });
            JobResult::FontRestored(result)
        }
        Task::CheckImportTarget { dest } => JobResult::ImportTargetChecked {
            exists: dest.exists(),
        },
        Task::ImportFont { paths, src, mode } => {
            let result = crate::fonts::importer::import_file(&paths, &src, &mode)
                .map_err(|error| error.to_string());
            JobResult::FontImported(result)
        }
        Task::Download { paths, name, url } => {
            let name_for_progress = name.clone();
            let tx_for_progress = tx.clone();
            let progress = move |received: u64, total: Option<u64>| {
                let message = Msg::TaskProgress {
                    owner,
                    job,
                    name: name_for_progress.clone(),
                    received,
                    total,
                };
                match tx_for_progress.try_send(message) {
                    Ok(()) | Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {}
                }
            };
            let result = crate::fonts::downloader::download_cancellable(
                &url,
                || cancel.is_cancelled(),
                progress,
            )
            .and_then(|bytes| {
                crate::fonts::downloader::install_bytes(&paths, &name, &bytes)
                    .map_err(|error| error.to_string())
            });
            JobResult::Downloaded(result)
        }
        Task::LoadTerminalEditor { paths, source } => {
            let target = match source {
                TerminalLoadSource::Initial => {
                    library::active_theme_path(&paths.colors_properties())
                }
                TerminalLoadSource::Explicit(target) => target,
            };
            let (base, error) = match &target {
                Some(path) => match read_colors(path) {
                    Ok(colors) => (colors, None),
                    Err(error) => (TerminalColors::default(), Some(error.to_string())),
                },
                None => (TerminalColors::default(), None),
            };
            JobResult::TerminalLoaded(TerminalLoadData {
                target,
                base,
                error,
            })
        }
        Task::SaveTerminalTheme {
            paths,
            target,
            colors,
            mode,
            backup,
            overwrite,
        } => JobResult::TerminalSaved(save_terminal_theme(
            &paths, target, colors, mode, backup, overwrite,
        )),
        Task::LoadAppTheme { paths } => {
            let result =
                read_app_theme(&paths.termux_properties()).map_err(|error| error.to_string());
            JobResult::AppThemeLoaded(result)
        }
        Task::SaveAppTheme {
            paths,
            values,
            backup,
        } => JobResult::AppThemeSaved(save_app_theme(&paths, values, backup)),
    }
}

fn save_terminal_theme(
    paths: &Paths,
    target: PathBuf,
    colors: TerminalColors,
    mode: TerminalSaveMode,
    backup: Option<bool>,
    overwrite: Option<bool>,
) -> Result<TerminalSaveStep, String> {
    if mode == TerminalSaveMode::New && overwrite.is_none() && target.exists() {
        return Ok(TerminalSaveStep::NeedsOverwrite { target, colors });
    }
    let colors_properties = paths.colors_properties();
    let config_exists = colors_properties.exists() || colors_properties.is_symlink();
    if backup.is_none() && config_exists {
        return Ok(TerminalSaveStep::NeedsBackup { target, colors });
    }
    if backup == Some(true) && config_exists {
        make_backup(&colors_properties, &paths.backups_dir(), "colors")
            .map_err(|error| format!("could not back up the current config: {error}"))?;
    }
    write_colors(&target, &colors, true)
        .map_err(|error| format!("could not save {}: {error}", target.display()))?;
    let same = match (
        std::fs::canonicalize(&target),
        std::fs::canonicalize(&colors_properties),
    ) {
        (Ok(target), Ok(active)) => target == active,
        _ => false,
    };
    if !same {
        library::apply_theme(&target, &colors_properties)
            .map_err(|error| format!("could not activate {}: {error}", target.display()))?;
    }
    let name = target
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| target.display().to_string());
    let canonical_target = std::fs::canonicalize(&target).unwrap_or(target);
    Ok(TerminalSaveStep::Saved {
        target: canonical_target,
        colors,
        name,
    })
}

fn save_app_theme(
    paths: &Paths,
    values: AppTheme,
    backup: Option<bool>,
) -> Result<AppThemeSaveStep, String> {
    let path = paths.termux_properties();
    if backup.is_none() && path.exists() {
        return Ok(AppThemeSaveStep::NeedsBackup);
    }
    if backup == Some(true) && path.exists() {
        make_backup(&path, &paths.backups_dir(), "termux")
            .map_err(|error| format!("could not back up termux.properties: {error}"))?;
    }
    write_app_theme(&path, &values, true)
        .map_err(|error| format!("could not save {}: {error}", path.display()))?;
    Ok(AppThemeSaveStep::Saved)
}
