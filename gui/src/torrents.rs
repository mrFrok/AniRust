// SPDX-License-Identifier: GPL-3.0-or-later

//! Desktop settings and the handoff from a prepared torrent to the player.

use std::cell::RefCell;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use anirust_api::{Dubber, Episode, Release};
use anirust_extract::{ResolvedStream, SkipRange, StreamKind, StreamVariant};
use anirust_player::{Player, Track, TrackKind};
use anirust_torrent::{
    Config, EpisodeRange, PrepareRequest, Prepared, ProwlarrConfig, RangeKind, SearchQuery,
    SourceStatus, SubtitleLanguage, TorrServerConfig, TorrentService, Voice, known_group,
    normalize, parse_title,
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use slint::ComponentHandle;
use tempfile::NamedTempFile;
use tokio::sync::{oneshot, watch};
use url::Url;

use crate::torrserver_manage::{self, ManagedServer, Progress};
use crate::{MainWindow, TorrentOptions, TorrentSettings, tasks};

const SEARCH_TIMEOUT: Duration = Duration::from_secs(6);
const SUBTITLE_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Serialize, Deserialize)]
#[serde(default)]
pub struct TorrentPreferences {
    enabled: bool,
    decided: bool,
    managed: bool,
    torrserver_url: String,
    torrserver_username: String,
    torrserver_password: String,
    prowlarr_url: String,
    prowlarr_api_key: String,
    anilibria: bool,
    rutor: bool,
    nyaa: bool,
    allow_passkey: bool,
}

impl Default for TorrentPreferences {
    fn default() -> Self {
        Self {
            enabled: false,
            decided: false,
            managed: true,
            torrserver_url: TorrServerConfig::default().base_url,
            torrserver_username: String::new(),
            torrserver_password: String::new(),
            prowlarr_url: String::new(),
            prowlarr_api_key: String::new(),
            anilibria: true,
            rutor: true,
            nyaa: true,
            allow_passkey: false,
        }
    }
}

impl TorrentPreferences {
    fn path() -> Option<PathBuf> {
        Some(dirs::config_dir()?.join("anirust").join("torrents.json"))
    }

    fn load(path: &Path) -> Self {
        let Some(data) = std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        else {
            return Self::default();
        };
        let legacy_consent = data.get("decided").is_none();
        let legacy_mode = data.get("managed").is_none();
        let Ok(mut prefs) = serde_json::from_value::<Self>(data) else {
            return Self::default();
        };
        if legacy_consent && prefs.enabled {
            prefs.decided = true;
        }
        if legacy_mode {
            let url = prefs.torrserver_url.trim().trim_end_matches('/');
            prefs.managed = url.is_empty() || url == TorrServerConfig::default().base_url;
        }
        if (legacy_mode || (legacy_consent && prefs.enabled))
            && let Err(error) = prefs.save(path)
        {
            tracing::warn!(%error, "could not save the migrated torrent preferences");
        }
        prefs
    }

    fn save(&self, path: &Path) -> Result<()> {
        let parent = path.parent().context("no parent for torrent preferences")?;
        std::fs::create_dir_all(parent)?;
        // The file contains credentials. Use the private permissions of a
        // temporary file and replace the old settings only once it is written.
        let file = NamedTempFile::new_in(parent)?;
        serde_json::to_writer_pretty(file.as_file(), self)?;
        file.persist(path)?;
        Ok(())
    }

    fn external_server(&self) -> Option<TorrServerConfig> {
        Some(TorrServerConfig {
            base_url: server_url(&self.torrserver_url)?,
            username: Some(self.torrserver_username.clone()),
            password: Some(self.torrserver_password.clone()),
        })
    }

    fn config(&self, torrserver: TorrServerConfig) -> Config {
        Config {
            torrserver: Some(torrserver),
            allow_passkey: self.allow_passkey,
            ..self.source_config()
        }
    }

    fn wants_managed(&self) -> bool {
        self.decided && self.enabled && self.managed
    }

    fn source_config(&self) -> Config {
        let api_key = self.prowlarr_api_key.trim();
        let prowlarr = server_url(&self.prowlarr_url)
            .filter(|_| !api_key.is_empty())
            .map(|base_url| ProwlarrConfig {
                base_url,
                api_key: api_key.to_owned(),
            });
        Config {
            torrserver: None,
            prowlarr,
            anilibria: self.anilibria,
            rutor: self.rutor,
            nyaa: self.nyaa,
            search_timeout: SEARCH_TIMEOUT,
            ..Config::default()
        }
    }

    fn show(&self) -> TorrentOptions {
        TorrentOptions {
            enabled: self.decided && self.enabled,
            managed: self.managed,
            torrserver_url: self.torrserver_url.as_str().into(),
            torrserver_username: self.torrserver_username.as_str().into(),
            torrserver_password: self.torrserver_password.as_str().into(),
            prowlarr_url: self.prowlarr_url.as_str().into(),
            prowlarr_api_key: self.prowlarr_api_key.as_str().into(),
            anilibria: self.anilibria,
            rutor: self.rutor,
            nyaa: self.nyaa,
            allow_passkey: self.allow_passkey,
        }
    }
}

impl From<TorrentOptions> for TorrentPreferences {
    fn from(options: TorrentOptions) -> Self {
        Self {
            enabled: options.enabled,
            decided: true,
            managed: options.managed,
            torrserver_url: options.torrserver_url.into(),
            torrserver_username: options.torrserver_username.into(),
            torrserver_password: options.torrserver_password.into(),
            prowlarr_url: options.prowlarr_url.into(),
            prowlarr_api_key: options.prowlarr_api_key.into(),
            anilibria: options.anilibria,
            rutor: options.rutor,
            nyaa: options.nyaa,
            allow_passkey: options.allow_passkey,
        }
    }
}

fn server_url(value: &str) -> Option<String> {
    let url = Url::parse(value.trim()).ok()?;
    // Login details belong in headers; reject a URL that would put them in
    // mpv's path, logs, or TorrServer's stream links.
    (matches!(url.scheme(), "http" | "https")
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none())
    .then(|| url.as_str().trim_end_matches('/').to_owned())
}

pub struct Settings {
    path: Option<PathBuf>,
    prefs: TorrentPreferences,
    pub playback: Option<Arc<Service>>,
    managed: Option<ManagedServer>,
    managed_work: ManagedWork,
    revision: u64,
}

impl Settings {
    pub fn load(http: &reqwest::Client) -> Self {
        Self::load_from(http, TorrentPreferences::path())
    }

    fn load_from(http: &reqwest::Client, path: Option<PathBuf>) -> Self {
        let prefs = path
            .as_deref()
            .map(TorrentPreferences::load)
            .unwrap_or_default();
        let mut settings = Self {
            path,
            prefs,
            playback: None,
            managed: None,
            managed_work: ManagedWork::Idle,
            revision: 0,
        };
        settings.refresh_playback(http);
        settings
    }

    pub fn needs_decision(&self) -> bool {
        !self.prefs.decided
    }

    /// Settings edits and both onboarding buttons use the same save path.
    fn update(&mut self, http: &reqwest::Client, options: TorrentOptions) -> Result<()> {
        self.prefs = options.into();
        self.revision = self.revision.wrapping_add(1);
        self.refresh_playback(http);
        let path = self.path.as_deref().context("no configuration directory")?;
        self.prefs.save(path)
    }

    fn refresh_playback(&mut self, http: &reqwest::Client) {
        let server = if self.prefs.managed {
            self.managed.as_ref().map(managed_config)
        } else {
            self.prefs.external_server()
        };
        self.playback = server
            .filter(|_| self.prefs.enabled && self.prefs.decided)
            .map(|server| Service::configured(http, self.prefs.config(server)));
    }

    fn needs_managed_setup(&self) -> bool {
        self.prefs.wants_managed() && self.managed.is_none() && self.managed_work.is_idle()
    }

    /// Once the event loop returns, stop the child even if it just finished
    /// startup and its handoff to the window has not run yet.
    pub fn shutdown(&mut self) {
        match std::mem::take(&mut self.managed_work) {
            ManagedWork::Setup(job) => {
                let _ = job.cancel.send(());
                let _ = job.finished.recv_timeout(Duration::from_secs(3));
                drop(take_started(&job.started));
            }
            ManagedWork::Stopping(finished) => {
                let _ = finished.recv_timeout(Duration::from_secs(3));
            }
            ManagedWork::Idle => {}
        }
        drop(self.managed.take());
    }
}

pub fn wire(window: &MainWindow, settings: &Rc<RefCell<Settings>>, http: &reqwest::Client) {
    let ui = window.global::<TorrentSettings>();
    {
        let settings = settings.borrow();
        ui.set_options(settings.prefs.show());
        ui.set_show_consent(settings.needs_decision());
        ui.set_managed_supported(torrserver_manage::supported());
        ui.set_prowlarr_configured(settings.prefs.source_config().prowlarr.is_some());
    }

    sync_managed(window, settings, http);
    let weak = window.as_weak();
    let settings_for_save = Rc::clone(settings);
    let client = http.clone();
    ui.on_save(move |options| {
        let Some(window) = weak.upgrade() else { return };
        let mut current = settings_for_save.borrow_mut();
        if let Err(error) = current.update(&client, options) {
            tracing::warn!(%error, "could not save torrent preferences");
        }
        let ui = window.global::<TorrentSettings>();
        ui.set_status("".into());
        ui.set_show_consent(false);
        ui.set_prowlarr_configured(current.prefs.source_config().prowlarr.is_some());
        ui.set_sources_checking(false);
        // The results belong to the previous settings, including sources
        // that are no longer configured.
        SourceChecks::default().show(&window);
        drop(current);
        sync_managed(&window, &settings_for_save, &client);
    });

    wire_source_checks(window, settings, http.clone());

    let weak = window.as_weak();
    let current = Rc::clone(settings);
    let http = http.clone();
    ui.on_check(move || {
        let Some(window) = weak.upgrade() else { return };
        let ui = window.global::<TorrentSettings>();
        if current.borrow().prefs.managed {
            check_managed(&window, &current, &http);
            return;
        }
        let (config, revision) = {
            let current = current.borrow();
            (
                current
                    .prefs
                    .external_server()
                    .map(|server| current.prefs.config(server)),
                current.revision,
            )
        };
        let Some(config) = config else {
            ui.set_status("invalid-url".into());
            return;
        };
        ui.set_status("checking".into());
        let service = TorrentService::new(http.clone(), config);
        let weak = weak.clone();
        let current = Rc::clone(&current);
        tasks::spawn(
            async move {
                match tokio::time::timeout(Duration::from_secs(5), service.health()).await {
                    Ok(Ok(_)) => "connected",
                    Ok(Err(error)) => {
                        tracing::debug!(%error, "TorrServer connection check failed");
                        "unreachable"
                    }
                    Err(_) => "unreachable",
                }
            },
            move |status| {
                if current.borrow().revision == revision
                    && let Some(window) = weak.upgrade()
                {
                    window.global::<TorrentSettings>().set_status(status.into());
                }
            },
        );
    });
}

#[derive(Default)]
enum ManagedWork {
    #[default]
    Idle,
    Setup(ManagedSetup),
    Stopping(mpsc::Receiver<()>),
}

impl ManagedWork {
    fn is_idle(&self) -> bool {
        matches!(self, Self::Idle)
    }
}

struct ManagedSetup {
    wanted: Arc<AtomicBool>,
    cancel: oneshot::Sender<()>,
    finished: mpsc::Receiver<()>,
    started: Arc<Mutex<Option<ManagedServer>>>,
}

#[derive(Clone, Copy)]
enum SetupProgress {
    Fetching(Progress),
    Starting,
}

fn managed_config(server: &ManagedServer) -> TorrServerConfig {
    TorrServerConfig {
        base_url: server.base_url().to_owned(),
        username: None,
        password: None,
    }
}

fn take_started(started: &Mutex<Option<ManagedServer>>) -> Option<ManagedServer> {
    started
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .take()
}

fn sync_managed(window: &MainWindow, settings: &Rc<RefCell<Settings>>, http: &reqwest::Client) {
    let mut current = settings.borrow_mut();
    let wanted = current.prefs.wants_managed();
    if let ManagedWork::Setup(job) = &current.managed_work {
        job.wanted.store(wanted, Ordering::Relaxed);
    }
    if !wanted {
        if let Some(server) = current.managed.take() {
            drop(current);
            stop_managed(window, settings, http, server, false);
        }
        return;
    }
    if current.needs_managed_setup() {
        drop(current);
        start_managed(window, settings, http);
    }
}

fn stop_managed(
    window: &MainWindow,
    settings: &Rc<RefCell<Settings>>,
    http: &reqwest::Client,
    server: ManagedServer,
    failed: bool,
) {
    let (done, finished) = mpsc::channel();
    let revision = {
        let mut current = settings.borrow_mut();
        current.managed_work = ManagedWork::Stopping(finished);
        current.revision
    };
    let ui = window.global::<TorrentSettings>();
    ui.set_managed_checking(false);
    ui.set_managed_state("stopping".into());
    let weak = window.as_weak();
    let settings = Rc::clone(settings);
    let http = http.clone();
    tasks::spawn(
        async move {
            let _ = tokio::task::spawn_blocking(move || {
                let _done = done;
                drop(server);
            })
            .await;
        },
        move |()| {
            let unchanged = {
                let mut current = settings.borrow_mut();
                current.managed_work = ManagedWork::Idle;
                current.revision == revision
            };
            if let Some(window) = weak.upgrade() {
                let ui = window.global::<TorrentSettings>();
                if failed && unchanged {
                    ui.set_managed_state("failed".into());
                } else {
                    ui.set_managed_state("".into());
                    sync_managed(&window, &settings, &http);
                }
            }
        },
    );
}

fn start_managed(window: &MainWindow, settings: &Rc<RefCell<Settings>>, http: &reqwest::Client) {
    let ui = window.global::<TorrentSettings>();
    if !torrserver_manage::supported() {
        ui.set_managed_state("unsupported".into());
        return;
    }
    let (progress, mut updates) = watch::channel(SetupProgress::Starting);
    let (cancel, cancelled) = oneshot::channel();
    let (done, finished) = mpsc::channel();
    let wanted = Arc::new(AtomicBool::new(true));
    let started = Arc::new(Mutex::new(None));
    settings.borrow_mut().managed_work = ManagedWork::Setup(ManagedSetup {
        wanted: Arc::clone(&wanted),
        cancel,
        finished,
        started: Arc::clone(&started),
    });
    ui.set_managed_state("preparing".into());
    ui.set_managed_progress("".into());

    let weak = window.as_weak();
    let reporter = slint::spawn_local(async move {
        while updates.changed().await.is_ok() {
            let Some(window) = weak.upgrade() else { return };
            let ui = window.global::<TorrentSettings>();
            match *updates.borrow_and_update() {
                SetupProgress::Fetching(Progress::Fetching { done, total }) => {
                    let progress = total.filter(|&total| total > 0).map_or_else(
                        || format!("{} MiB", done / (1024 * 1024)),
                        |total| format!("{}%", (done.saturating_mul(100) / total).min(100)),
                    );
                    ui.set_managed_progress(progress.into());
                    ui.set_managed_state("fetching".into());
                }
                SetupProgress::Starting => ui.set_managed_state("starting".into()),
            }
        }
    });

    let weak = window.as_weak();
    let settings = Rc::clone(settings);
    let http = http.clone();
    let client = http.clone();
    tasks::spawn(
        async move {
            let _done = done;
            let setup = async {
                if torrserver_manage::installed().is_none() {
                    progress.send_replace(SetupProgress::Fetching(Progress::Fetching {
                        done: 0,
                        total: None,
                    }));
                }
                let report = progress.clone();
                let binary = torrserver_manage::ensure(&client, move |event| {
                    report.send_replace(SetupProgress::Fetching(event));
                })
                .await?;
                if !wanted.load(Ordering::Relaxed) {
                    return Ok(None);
                }
                progress.send_replace(SetupProgress::Starting);
                ManagedServer::start(&client, &binary).await.map(Some)
            };
            let outcome = tokio::select! {
                biased;
                _ = cancelled => return Ok(()),
                outcome = setup => outcome,
            }?;
            *started
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner) = outcome;
            Ok::<(), String>(())
        },
        move |result| {
            if let Ok(reporter) = reporter {
                reporter.abort();
            }
            let ManagedWork::Setup(job) = std::mem::take(&mut settings.borrow_mut().managed_work)
            else {
                return;
            };
            let server = take_started(&job.started);
            let Some(window) = weak.upgrade() else { return };
            let ui = window.global::<TorrentSettings>();
            match (result, server) {
                (Ok(()), Some(server)) if settings.borrow().prefs.wants_managed() => {
                    {
                        let mut current = settings.borrow_mut();
                        tracing::info!(port = server.port(), "managed TorrServer is ready");
                        current.managed = Some(server);
                        current.refresh_playback(&http);
                    }
                    ui.set_managed_state("ready".into());
                    check_managed(&window, &settings, &http);
                }
                (Ok(()), Some(server)) => stop_managed(&window, &settings, &http, server, false),
                (Ok(()), None) => {
                    ui.set_managed_state("".into());
                    sync_managed(&window, &settings, &http);
                }
                (Err(error), _) => {
                    tracing::warn!(%error, "managed TorrServer setup failed");
                    ui.set_managed_state("failed".into());
                }
            }
        },
    );
}

fn check_managed(window: &MainWindow, settings: &Rc<RefCell<Settings>>, http: &reqwest::Client) {
    let current = settings.borrow();
    if !current.prefs.wants_managed() {
        return;
    }
    let Some(server) = current.managed.as_ref() else {
        drop(current);
        sync_managed(window, settings, http);
        return;
    };
    let ui = window.global::<TorrentSettings>();
    if ui.get_managed_checking() {
        return;
    }
    ui.set_managed_checking(true);
    let config = managed_config(server);
    let url = config.base_url.clone();
    drop(current);
    let service = TorrentService::new(
        http.clone(),
        Config {
            torrserver: Some(config),
            ..Config::default()
        },
    );
    let weak = window.as_weak();
    let settings = Rc::clone(settings);
    let http = http.clone();
    tasks::spawn(
        async move {
            let alive = tokio::time::timeout(Duration::from_secs(3), service.health())
                .await
                .is_ok_and(|result| result.is_ok());
            if !alive {
                return None;
            }
            let ffprobe =
                match tokio::time::timeout(Duration::from_secs(2), service.ffprobe_available())
                    .await
                {
                    Ok(Ok(available)) => available,
                    // Older TorrServer versions do not expose the status route.
                    // Check the directories its manager gives the child instead.
                    _ => local_ffprobe(),
                };
            Some(ffprobe)
        },
        move |result| {
            let Some(window) = weak.upgrade() else { return };
            let mut current = settings.borrow_mut();
            if !current
                .managed
                .as_ref()
                .is_some_and(|server| server.base_url() == url)
            {
                return;
            }
            let ui = window.global::<TorrentSettings>();
            ui.set_managed_checking(false);
            match result {
                Some(true) => ui.set_managed_state("ready".into()),
                Some(false) => ui.set_managed_state("no-ffprobe".into()),
                None => {
                    current.playback = None;
                    if let Some(server) = current.managed.take() {
                        drop(current);
                        stop_managed(&window, &settings, &http, server, true);
                    }
                }
            }
        },
    );
}

fn local_ffprobe() -> bool {
    let name = if cfg!(windows) {
        "ffprobe.exe"
    } else {
        "ffprobe"
    };
    let binary = torrserver_manage::binary_path();
    torrserver_manage::tool_paths(binary.as_deref().and_then(Path::parent))
        .into_iter()
        .any(|directory| {
            let Ok(metadata) = directory.join(name).metadata() else {
                return false;
            };
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
            }
            #[cfg(not(unix))]
            metadata.is_file()
        })
}

#[derive(Default)]
struct SourceChecks {
    anilibria: &'static str,
    rutor: &'static str,
    nyaa: &'static str,
    prowlarr: &'static str,
}

impl SourceChecks {
    fn for_config(config: &Config, status: &'static str) -> Self {
        let key = |enabled| if enabled { status } else { "" };
        Self {
            anilibria: key(config.anilibria),
            rutor: key(config.rutor),
            nyaa: key(config.nyaa),
            prowlarr: key(config.prowlarr.is_some()),
        }
    }

    fn apply(&mut self, status: SourceStatus) {
        let key = match status.name.as_str() {
            "AniLibria" => &mut self.anilibria,
            "Rutor" => &mut self.rutor,
            "Nyaa" => &mut self.nyaa,
            "Prowlarr" => &mut self.prowlarr,
            _ => return,
        };
        *key = if status.reachable { "ok" } else { "blocked" };
        if !status.reachable {
            tracing::debug!(tracker = %status.name, detail = %status.detail, "tracker check failed");
        }
    }

    fn show(&self, window: &MainWindow) {
        let ui = window.global::<TorrentSettings>();
        ui.set_anilibria_status(self.anilibria.into());
        ui.set_rutor_status(self.rutor.into());
        ui.set_nyaa_status(self.nyaa.into());
        ui.set_prowlarr_status(self.prowlarr.into());
    }
}

async fn check_sources(http: reqwest::Client, config: Config) -> SourceChecks {
    let wait = config.search_timeout + Duration::from_secs(1);
    let mut checks = SourceChecks::for_config(&config, "blocked");
    let service = TorrentService::new(http, config);
    if let Ok(statuses) = tokio::time::timeout(wait, service.check_sources()).await {
        for status in statuses {
            checks.apply(status);
        }
    }
    checks
}

fn wire_source_checks(
    window: &MainWindow,
    settings: &Rc<RefCell<Settings>>,
    http: reqwest::Client,
) {
    let weak = window.as_weak();
    let settings = Rc::clone(settings);
    window
        .global::<TorrentSettings>()
        .on_check_sources(move || {
            let Some(window) = weak.upgrade() else { return };
            let ui = window.global::<TorrentSettings>();
            if ui.get_sources_checking() {
                return;
            }
            let (config, revision) = {
                let settings = settings.borrow();
                (settings.prefs.source_config(), settings.revision)
            };
            ui.set_sources_checking(true);
            SourceChecks::for_config(&config, "checking").show(&window);

            let weak = weak.clone();
            let settings = Rc::clone(&settings);
            tasks::spawn(check_sources(http.clone(), config), move |checks| {
                if settings.borrow().revision == revision
                    && let Some(window) = weak.upgrade()
                {
                    checks.show(&window);
                    window
                        .global::<TorrentSettings>()
                        .set_sources_checking(false);
                }
            });
        });
}

pub struct Service {
    service: TorrentService,
    // A click can arrive while the episode list's prefetch is probing the
    // same torrent. Keep its temporary adds and drops from racing the click.
    preparing: tokio::sync::Mutex<()>,
}

impl Service {
    fn configured(http: &reqwest::Client, config: Config) -> Arc<Self> {
        Arc::new(Self {
            service: TorrentService::new(http.clone(), config),
            preparing: tokio::sync::Mutex::new(()),
        })
    }

    pub fn warm(self: Arc<Self>, request: PrepareRequest) {
        tasks::background(async move {
            if let Ok(_guard) = self.preparing.try_lock() {
                self.prepare_inner(&request).await;
            }
        });
    }

    pub async fn prepare(self: Arc<Self>, request: PrepareRequest) -> Option<Prepared> {
        // The resolver can stop waiting even before we get the lock. The
        // detached task still checks the cache, probes if needed, and cleans up.
        let preparing = tokio::spawn(async move {
            let _guard = self.preparing.lock().await;
            self.prepare_inner(&request).await
        });
        match preparing.await {
            Ok(result) => result,
            Err(error) => {
                tracing::debug!(%error, "torrent preparation task failed");
                None
            }
        }
    }

    async fn prepare_inner(&self, request: &PrepareRequest) -> Option<Prepared> {
        match self.service.prepare(request).await {
            Ok(result) => {
                if result.is_none() {
                    tracing::debug!("no torrent matched the chosen episode and track");
                }
                result
            }
            Err(error) => {
                tracing::debug!(%error, "could not prepare a torrent");
                None
            }
        }
    }
}

pub fn request(release: &Release, dubber: &Dubber, episode: &Episode) -> Option<PrepareRequest> {
    if dubber.name.trim().is_empty() {
        return None;
    }
    let titles = [
        &release.title_ru,
        &release.title_original,
        &release.title_alt,
    ]
    .into_iter()
    .map(|title| title.trim())
    .filter(|title| !title.is_empty())
    .collect::<Vec<_>>();
    if titles.is_empty() {
        return None;
    }
    // Keep the Japanese/English names for the strict match. The Russian
    // localization is what differs between the catalogue and the trackers.
    let has_cyrillic = |text: &str| text.chars().any(|c| ('\u{0400}'..='\u{04FF}').contains(&c));
    let mut original_titles: Vec<String> = Vec::new();
    for title in std::iter::once(release.title_original.as_str())
        .chain(release.title_alt.split(['\n', '\r', '/', '|']))
    {
        let title = title.trim();
        if !title.is_empty()
            && !has_cyrillic(title)
            && !original_titles.iter().any(|known| known == title)
        {
            original_titles.push(title.to_owned());
        }
    }
    let mut parsed = titles.iter().map(|title| parse_title(title, None));
    let movie = matches!(
        release.category.name.trim().to_lowercase().as_str(),
        "фильм"
            | "полнометражное"
            | "полнометражный фильм"
            | "movie"
            | "film"
    ) || parsed
        .clone()
        .any(|title| title.episodes.kind == RangeKind::Movie);
    let season = parsed.find_map(|title| title.season);
    let mut query = SearchQuery::new(
        titles,
        episode.position,
        Voice::from_dubber(&dubber.name, dubber.is_sub),
    )
    .with_original_titles(original_titles)
    .with_year(release.year.trim().parse().ok())
    .with_season(season)
    .with_anilibria_id(anilibria_id(&episode.url));
    query.range = movie.then(EpisodeRange::movie);
    let mut request = PrepareRequest::new(query).with_display(
        Some(format!("{} — {}", release.title(), episode.position)),
        Some(release.poster_url()),
    );
    request.category = Some(if movie { "movie" } else { "tv" }.to_owned());
    Some(request)
}

fn anilibria_id(url: &str) -> Option<i64> {
    const HOSTS: &[&str] = &[
        "libria.fun",
        "anilibria.tv",
        "anilibria.top",
        "anilib.one",
        "aniliberty.top",
    ];
    let url = Url::parse(url).ok()?;
    let host = url.host_str()?.trim_end_matches('.');
    if !HOSTS.iter().any(|domain| {
        host == *domain
            || host
                .strip_suffix(domain)
                .is_some_and(|prefix| prefix.ends_with('.'))
    }) {
        return None;
    }
    url.query_pairs()
        .find(|(key, _)| key == "id")?
        .1
        .parse()
        .ok()
        .filter(|&id| id > 0)
}

pub struct Playback {
    pub stream: ResolvedStream,
    pub quality: String,
    pub tracks: Tracks,
}

impl Playback {
    pub async fn from_prepared(http: &reqwest::Client, mut prepared: Prepared) -> Result<Self> {
        let external = if prepared.subtitle.is_none() && !prepared.external_subtitles.is_empty() {
            Some(download_subtitle(http, &prepared).await?)
        } else {
            None
        };
        // Prefer the probed height; the service's height may include a
        // resolution guessed from the torrent's name.
        prepared.height = prepared.media.height();
        let quality = prepared.quality_label();
        let opening = prepared.opening.map(|range| SkipRange {
            start: range.start,
            end: range.end,
        });
        Ok(Self {
            quality,
            stream: ResolvedStream {
                variants: vec![StreamVariant {
                    height: prepared.height,
                    url: prepared.url,
                    kind: StreamKind::Progressive,
                }],
                headers: prepared.headers,
                opening,
                ..ResolvedStream::default()
            },
            tracks: Tracks {
                audio: prepared.audio,
                subtitle: prepared.subtitle,
                external,
            },
        })
    }
}

pub struct Tracks {
    audio: Option<anirust_torrent::Track>,
    subtitle: Option<anirust_torrent::Track>,
    external: Option<NamedTempFile>,
}

impl Tracks {
    /// mpv's ids are relative to the track type, not ffprobe's stream indices.
    pub fn apply(&self, player: &Player) -> Result<()> {
        let tracks = player.tracks();
        let audio = self
            .audio
            .as_ref()
            .map(|wanted| {
                track_id(&tracks, TrackKind::Audio, wanted)
                    .context("could not identify the chosen audio")
            })
            .transpose()?;
        if let Some(wanted) = &self.subtitle {
            let id = track_id(&tracks, TrackKind::Subtitle, wanted)
                .context("could not identify the chosen subtitle")?;
            player.set_subtitle_track(Some(id))?;
        } else if let Some(file) = &self.external {
            player.load_subtitle_file(file.path())?;
        }
        player.set_audio_track(audio)?;
        Ok(())
    }
}

fn track_id(tracks: &[Track], kind: TrackKind, wanted: &anirust_torrent::Track) -> Option<i64> {
    let tracks = tracks
        .iter()
        .filter(|track| track.kind == kind && !track.external);
    let title = normalize(&wanted.title);
    let language = wanted.language.trim();
    let by_title = |track: &&Track| {
        !title.is_empty()
            && track
                .title
                .as_ref()
                .is_some_and(|actual| normalize(actual) == title)
    };
    let by_language = |track: &&Track| {
        !language.is_empty() && same_language(language, track.lang.as_deref().unwrap_or("und"))
    };
    // A title wins when it is unique; language can disambiguate equal titles
    // or stand on its own when a title is missing. Never take the first of
    // several same-language dubs.
    let mut named = tracks.clone().filter(by_title).peekable();
    if named.peek().is_some() {
        return unique_id(named.clone()).or_else(|| unique_id(named.filter(by_language)));
    }
    if title.is_empty() && language.is_empty() {
        return unique_id(tracks);
    }
    let mut matching = tracks.filter(by_language);
    let track = matching.next()?;
    let expected_group = known_group(&wanted.title);
    let actual_group = track.title.as_deref().and_then(known_group);
    let other_studio = expected_group
        .zip(actual_group)
        .is_some_and(|(expected, actual)| expected != actual);
    (matching.next().is_none() && !other_studio).then_some(track.id)
}

fn unique_id<'a>(mut tracks: impl Iterator<Item = &'a Track>) -> Option<i64> {
    let id = tracks.next()?.id;
    tracks.next().is_none().then_some(id)
}

fn same_language(expected: &str, actual: &str) -> bool {
    expected.eq_ignore_ascii_case(actual.trim())
        || [SubtitleLanguage::Russian, SubtitleLanguage::English]
            .into_iter()
            .any(|language| language.matches(expected) && language.matches(actual))
        || matches!(
            (
                expected.to_ascii_lowercase().as_str(),
                actual.trim().to_ascii_lowercase().as_str()
            ),
            (
                "ja" | "jpn" | "jap" | "japanese",
                "ja" | "jpn" | "jap" | "japanese"
            )
        )
}

async fn download_subtitle(http: &reqwest::Client, prepared: &Prepared) -> Result<NamedTempFile> {
    const MAX_BYTES: usize = 16 * 1024 * 1024;
    let subtitle = &prepared.external_subtitles[0];
    let url = Url::parse(&subtitle.url)?;
    let stream = Url::parse(&prepared.url)?;
    ensure!(
        url.scheme() == stream.scheme()
            && url.host_str() == stream.host_str()
            && url.port() == stream.port()
            && url.username().is_empty()
            && url.password().is_none(),
        "external subtitle is not on the TorrServer origin"
    );
    let suffix = match subtitle.format.trim().to_ascii_lowercase().as_str() {
        "ass" => ".ass",
        "ssa" => ".ssa",
        "srt" => ".srt",
        "vtt" => ".vtt",
        "sup" => ".sup",
        "sub" => ".sub",
        _ => bail!("unsupported external subtitle format"),
    };
    let mut request = http.get(url).timeout(SUBTITLE_TIMEOUT);
    for (name, value) in &prepared.headers {
        request = request.header(name.as_str(), value.as_str());
    }
    let mut response = request.send().await?.error_for_status()?;
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= MAX_BYTES,
            "external subtitle is too large"
        );
        bytes.extend_from_slice(&chunk);
    }
    ensure!(!bytes.is_empty(), "external subtitle is empty");
    tokio::task::spawn_blocking(move || {
        let mut file = tempfile::Builder::new()
            .prefix("anirust-")
            .suffix(suffix)
            .tempfile()?;
        file.write_all(&bytes)?;
        Ok(file)
    })
    .await?
}

#[cfg(test)]
mod tests {
    use super::*;
    use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
    use slint::platform::{Platform, WindowAdapter, set_platform};

    struct Headless;

    impl Platform for Headless {
        fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
            Ok(MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer))
        }
    }

    #[test]
    fn saving_tracker_settings_clears_previous_results() {
        set_platform(Box::new(Headless)).unwrap();
        let http = reqwest::Client::new();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("torrents.json");
        let settings = Rc::new(RefCell::new(Settings::load_from(&http, Some(path))));
        let window = MainWindow::new().unwrap();
        wire(&window, &settings, &http);
        let ui = window.global::<TorrentSettings>();
        let mut options = ui.get_options();
        options.prowlarr_url = "http://127.0.0.1:9696".into();
        options.prowlarr_api_key = "test-key".into();
        ui.invoke_save(options.clone());
        assert!(ui.get_prowlarr_configured());

        ui.set_anilibria_status("ok".into());
        ui.set_rutor_status("blocked".into());
        ui.set_nyaa_status("ok".into());
        ui.set_prowlarr_status("ok".into());
        ui.set_sources_checking(true);
        options.rutor = false;
        options.nyaa = false;
        options.prowlarr_api_key = "".into();
        ui.invoke_save(options);

        assert!(!ui.get_prowlarr_configured());
        assert!(!ui.get_sources_checking());
        assert!(ui.get_anilibria_status().is_empty());
        assert!(ui.get_rutor_status().is_empty());
        assert!(ui.get_nyaa_status().is_empty());
        assert!(ui.get_prowlarr_status().is_empty());
    }

    #[tokio::test]
    async fn a_tracker_that_drops_the_connection_is_reported_as_blocked() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let prefs = TorrentPreferences {
            torrserver_url: String::new(),
            prowlarr_url: format!("http://{}", listener.local_addr().unwrap()),
            prowlarr_api_key: "test-key".to_owned(),
            anilibria: false,
            rutor: false,
            nyaa: false,
            ..TorrentPreferences::default()
        };
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let config = prefs.source_config();
        assert!(config.torrserver.is_none());

        let peer = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            drop(socket);
        });
        let checks = check_sources(http, config).await;
        assert_eq!(checks.prowlarr, "blocked");
        assert_eq!([checks.anilibria, checks.rutor, checks.nyaa], ["", "", ""]);
        tokio::time::timeout(Duration::from_secs(1), peer)
            .await
            .expect("the check reached the local test peer")
            .unwrap();
    }

    #[test]
    fn fresh_settings_leave_torrents_off_until_the_viewer_chooses() {
        let http = reqwest::Client::new();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("torrents.json");
        let settings = Settings::load_from(&http, Some(path.clone()));

        assert!(settings.needs_decision());
        assert!(!settings.prefs.enabled);
        assert!(settings.prefs.managed);
        assert!(settings.playback.is_none());
        assert!(!path.exists());
    }

    #[test]
    fn previously_enabled_settings_are_migrated_without_prompting() {
        let http = reqwest::Client::new();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("torrents.json");
        std::fs::write(
            &path,
            r#"{"enabled":true,"torrserver_url":"http://nas:8090"}"#,
        )
        .unwrap();

        let settings = Settings::load_from(&http, Some(path.clone()));
        assert!(!settings.needs_decision());
        assert!(settings.playback.is_some());
        assert!(!settings.prefs.managed);
        let saved: TorrentPreferences =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert!(saved.decided);
        assert!(saved.enabled);
        assert!(!saved.managed);
        assert_eq!(saved.torrserver_url, "http://nas:8090");
    }

    #[test]
    fn legacy_default_endpoint_migrates_to_managed() {
        let http = reqwest::Client::new();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("torrents.json");
        std::fs::write(
            &path,
            r#"{"enabled":true,"torrserver_url":"http://127.0.0.1:8090/"}"#,
        )
        .unwrap();

        let settings = Settings::load_from(&http, Some(path.clone()));
        assert!(!settings.needs_decision());
        assert!(settings.needs_managed_setup());
        assert!(settings.playback.is_none());
        let saved: TorrentPreferences =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert!(saved.managed);
    }

    #[test]
    fn enabling_managed_requests_setup_before_enabling_playback() {
        let http = reqwest::Client::new();
        let directory = tempfile::tempdir().unwrap();
        let mut settings = Settings::load_from(&http, Some(directory.path().join("torrents.json")));
        assert!(!settings.needs_managed_setup());

        let mut options = settings.prefs.show();
        options.enabled = true;
        settings.update(&http, options.clone()).unwrap();
        assert!(settings.needs_managed_setup());
        assert!(settings.playback.is_none());
        assert!(!settings.needs_decision());

        let (_done, finished) = mpsc::channel();
        settings.managed_work = ManagedWork::Stopping(finished);
        assert!(!settings.needs_managed_setup());
        options.managed = false;
        settings.update(&http, options.clone()).unwrap();
        assert!(settings.playback.is_some());

        options.managed = true;
        options.enabled = false;
        settings.update(&http, options).unwrap();
        assert!(!settings.needs_managed_setup());
        assert!(settings.playback.is_none());
    }

    #[test]
    fn explicit_undecided_settings_are_not_migrated_or_enabled() {
        let http = reqwest::Client::new();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("torrents.json");
        std::fs::write(&path, r#"{"enabled":true,"decided":false}"#).unwrap();

        let settings = Settings::load_from(&http, Some(path));
        assert!(settings.needs_decision());
        assert!(settings.playback.is_none());
    }

    #[test]
    fn either_onboarding_choice_is_saved_and_restored() {
        set_platform(Box::new(Headless)).unwrap();
        let http = reqwest::Client::new();
        let directory = tempfile::tempdir().unwrap();
        for enabled in [false, true] {
            let path = directory.path().join(format!("{enabled}.json"));
            let settings = Rc::new(RefCell::new(Settings::load_from(&http, Some(path.clone()))));
            let window = MainWindow::new().unwrap();
            wire(&window, &settings, &http);
            let ui = window.global::<TorrentSettings>();
            assert!(ui.get_show_consent());

            let mut options = ui.get_options();
            // External mode can be configured headlessly without launching
            // a real child process or downloading the managed release.
            options.managed = false;
            options.enabled = enabled;
            ui.invoke_save(options);
            assert!(!ui.get_show_consent());

            let restored = Settings::load_from(&http, Some(path));
            assert!(!restored.needs_decision());
            assert_eq!(restored.prefs.enabled, enabled);
            assert_eq!(restored.playback.is_some(), enabled);
        }
    }

    #[tokio::test]
    async fn playback_timeout_leaves_preparation_running_behind_prefetch() {
        let service = Arc::new(Service {
            service: TorrentService::new(reqwest::Client::new(), Config::default()),
            preparing: tokio::sync::Mutex::new(()),
        });
        let prefetch = service.preparing.lock().await;
        let request = PrepareRequest::new(SearchQuery::new(
            ["A Title"],
            1,
            Voice::from_dubber("AniDUB", false),
        ));

        let result = tokio::time::timeout(
            Duration::from_millis(10),
            Arc::clone(&service).prepare(request),
        )
        .await;
        assert!(result.is_err());
        assert_eq!(Arc::strong_count(&service), 2);

        drop(prefetch);
        tokio::time::timeout(Duration::from_secs(1), async {
            while Arc::strong_count(&service) > 1 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the detached preparation finishes after prefetch releases the lock");
    }

    #[test]
    fn torrent_query_keeps_the_chosen_voice_and_uses_the_title_for_season() {
        let release = Release {
            title_ru: "Название".to_owned(),
            title_original: "A Title S02".to_owned(),
            title_alt: "Alternative title".to_owned(),
            year: "2025".to_owned(),
            season: 4,
            ..Release::default()
        };
        let dubber = Dubber {
            name: "AniDUB".to_owned(),
            ..Dubber::default()
        };
        let episode = Episode {
            position: 2,
            url: "https://anixart.libria.fun/public/iframe.php?id=570&ep=2".to_owned(),
            ..Episode::default()
        };
        let request = request(&release, &dubber, &episode).unwrap();
        assert_eq!(
            request.query.titles,
            ["Название", "A Title S02", "Alternative title"]
        );
        assert_eq!(
            request.query.original_titles,
            ["A Title S02", "Alternative title"]
        );
        assert_eq!(request.query.year, Some(2025));
        assert_eq!(request.query.season, Some(2));
        assert_eq!(request.query.episode, 2);
        assert_eq!(request.query.anilibria_id, Some(570));
        assert_eq!(request.query.voice, Voice::from_dubber("AniDUB", false));
        assert_eq!(request.query.range, None);
    }

    #[test]
    fn unrelated_urls_do_not_supply_anilibria_ids() {
        assert_eq!(anilibria_id("https://libria.fun.example.com/?id=570"), None);
        assert_eq!(anilibria_id("https://notlibria.fun/?id=570"), None);
        assert_eq!(anilibria_id("https://kodik.info/?id=570"), None);
    }

    #[test]
    fn mpv_track_matching_prefers_the_requested_title_and_rejects_another_dub() {
        let track = |id, title: &str| Track {
            id,
            kind: TrackKind::Audio,
            title: Some(title.to_owned()),
            lang: Some("rus".to_owned()),
            selected: false,
            external: false,
            codec: None,
        };
        let wanted = anirust_torrent::Track {
            index: 4,
            language: "ru".to_owned(),
            title: "AniDUB".to_owned(),
            codec: String::new(),
            channels: 2,
            bit_rate: None,
            default: false,
            forced: false,
        };
        let tracks = [track(1, "AniLibria"), track(7, "AniDUB")];
        assert_eq!(track_id(&tracks, TrackKind::Audio, &wanted), Some(7));
        assert_eq!(track_id(&tracks[..1], TrackKind::Audio, &wanted), None);

        let unknown_title = anirust_torrent::Track {
            title: String::new(),
            ..wanted
        };
        assert_eq!(track_id(&tracks, TrackKind::Audio, &unknown_title), None);
        assert_eq!(
            track_id(&tracks[1..], TrackKind::Audio, &unknown_title),
            Some(7)
        );
    }
}
