// SPDX-License-Identifier: GPL-3.0-or-later

// A release build on Windows is a window, not a console program with a
// window: no black box behind it. Debug builds keep the console for logs.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

//! AniRust.
//!
//! One window, two screens: the release screen chooses what to watch, the
//! player plays it. The player is a screen rather than a separate window, so
//! leaving an episode lands back on the release it came from instead of on
//! nothing.
//!
//! Nothing here blocks the event loop. Every lookup and every extractor run
//! goes through [`tasks`] and comes back on the UI thread.

mod adapt;
mod bench;
mod bookmarks;
mod bulletins;
mod channel_admin;
mod collections;
mod comments;
mod desktop;
mod discord;
mod downloads;
mod editor;
mod enhance;
mod feed;
mod gpus;
mod home;
mod motion;
mod notifications;
mod people;
mod playback_power;
mod preferences;
mod progress;
mod qr;
mod register;
mod relay;
mod release;
mod reports;
mod runtimes;
mod session;
mod settings;
mod standing;
mod tasks;
mod torrents;
mod torrserver_manage;
mod update;
mod video;
#[cfg(target_os = "linux")]
mod window_glass;

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use slint::{ComponentHandle, Model};

use anirust_api::{Client, EpisodeSort};
use anirust_extract::{Registry, ResolvedStream};
use anirust_player::frames::UpscaleNetwork;
use anirust_player::{
    Backend, Enhancement, FrameGeneration, MediaSource, Mlrt, Networks, PictureAdjust,
    PlaybackState, Player, PlayerConfig, RifeInstall, RifeModel, Status, TargetRate, Track,
    TrackKind, UpscaleMode, UpscalePreset, UpscaleQuality,
};

use crate::home::HomeState;
use crate::release::ReleaseState;
use crate::session::Session;
use crate::video::VideoBridge;

slint::include_modules!();

/// Where the feed and the profile sit on the rail. Named because two places
/// have to agree about each: the rail's own order, and what arriving there has
/// to fetch — neither is a grid, so nothing in `home` fetches for them.
const FEED_DESTINATION: i32 = 3;
const SETTINGS_DESTINATION: i32 = 6;
const PROFILE_DESTINATION: i32 = 4;

fn main() -> Result<()> {
    // Before anything starts a thread or a player: a card ROCm has no
    // kernels for is reported as its supported sibling, and the variable
    // must reach the VapourSynth process and `migraphx-driver`.
    let rocm_compat = gpus::apply_rocm_compat();
    let mut args = std::env::args().skip(1);
    let first = args.next();
    if first.as_deref() == Some("--version") {
        // A release build is a window, not a console program: started without
        // a redirected stdout it has no handle to print to, and a panicking
        // `println!` there leaves the caller waiting on a broken process.
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), "AniRust {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if first.as_deref() == Some(enhance::FLAG) {
        tracing_subscriber::fmt()
            .with_env_filter("anirust=info,anirust_player=info")
            .with_writer(std::io::stderr)
            .init();
        enhance::child_main(&args.collect::<Vec<_>>());
        return Ok(());
    }
    // The machine test runs without a window and prints its results to stdout.
    if first.as_deref() == Some(bench::FLAG) {
        tracing_subscriber::fmt()
            .with_env_filter("anirust=info,anirust_player=info")
            .with_writer(std::io::stderr)
            .init();
        bench::child_main(&args.next().unwrap_or_default());
        return Ok(());
    }
    // Which upscaling network this machine can carry, measured once.
    if first.as_deref() == Some(bench::AUTO_FLAG) {
        bench::auto_child_main(&args.next().unwrap_or_default());
        return Ok(());
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::builder()
                .with_default_directive("anirust=info".parse()?)
                .from_env_lossy(),
        )
        .with_writer(log_writer())
        .with_ansi(cfg!(not(all(windows, not(debug_assertions)))))
        .init();

    if let Some(compat) = &rocm_compat {
        tracing::info!(
            gfx = %compat.gfx,
            reported = compat.reported,
            "ROCm compatibility mode for an unsupported RDNA 2 card"
        );
    }

    let opening = release_id_from_args()?;
    tasks::init()?;
    relay::start();

    desktop::identify();
    let window = MainWindow::new().context("creating the window")?;
    window.set_app_version(env!("CARGO_PKG_VERSION").into());
    if let Some(compat) = &rocm_compat {
        window.set_runtime_compat(compat.gfx.as_str().into());
    }
    window.on_open_link(|url| release::open_in_browser(&url));
    desktop::wire_picture_in_picture(&window);
    let prefs = Rc::new(Cell::new(preferences::Preferences::load()));
    let settings = Rc::new(Settings::from_preferences(prefs.get().player.in_force()));
    let engine = recommended_engine(gpus::vendors(), &settings.offered);
    let presence = Rc::new(discord::Presence::start(prefs.get().discord_presence));
    wire_preferences(&window, &prefs, &presence);
    bench::wire(&window, &prefs, engine);

    let config = player_config();
    tracing::info!(hwdec = %config.hwdec, "player config");
    let player = Player::new(&config).context("creating the player")?;
    let bridge = Rc::new(VideoBridge::new(player).context("creating the video bridge")?);

    bridge
        .attach(
            &window,
            |window, frame| {
                window.set_video_frame(frame);
                window.set_has_video(true);
            },
            |window| {
                // The texture behind this image is borrowed, not copied, and
                // the context that made it is about to be torn down along with
                // the names in it. An empty image is what keeps a later frame
                // — in a re-created context, say — from sampling a name that no
                // longer means the video.
                window.set_video_frame(slint::Image::default());
            },
        )
        .context("attaching video to the window")?;

    let http = reqwest_client();
    let torrents = Rc::new(RefCell::new(torrents::Settings::load(&http)));
    let account = Rc::new(RefCell::new(Session::default()));
    let app = Rc::new(App {
        client: Rc::new(api_client().context("creating the API client")?),
        registry: Rc::new(Registry::new(http.clone())),
        http,
        torrents,
        bridge,
        release: Rc::new(RefCell::new(ReleaseState::new(Rc::new(RefCell::new(
            progress::Store::load(),
        ))))),
        home: Rc::new(RefCell::new(HomeState::new(Rc::clone(&account)))),
        collections: Rc::new(RefCell::new(collections::CollectionsState::default())),
        pending: Rc::new(RefCell::new(register::Pending::default())),
        qr: Rc::new(RefCell::new(qr::State::default())),
        email_change: Rc::new(RefCell::new(settings::EmailChange::default())),
        reports: Rc::new(RefCell::new(reports::ReportState::default())),
        standing: Rc::new(RefCell::new(standing::Standing::default())),
        editor: Rc::new(RefCell::new(editor::EditorState::default())),
        admin: Rc::new(RefCell::new(channel_admin::AdminState::default())),
        came_from: RefCell::new(None),
        feed: Rc::new(RefCell::new(feed::FeedState::new(Rc::clone(&account)))),
        comments: Rc::new(RefCell::new(comments::CommentsState::default())),
        notifications: Rc::new(RefCell::new(notifications::NotificationsState::default())),
        people: Rc::new(RefCell::new(people::PeopleState::default())),
        queue: Rc::new(RefCell::new({
            let (can_upscale, can_generate) = enhance::available(engine);
            downloads::Queue::new(engine, can_upscale, can_generate)
        })),
        account,
        playing: Rc::new(RefCell::new(None)),
        local_playback: RefCell::new(None),
        play_generation: Cell::new(0),
        torrent_start: RefCell::new(None),
        settings,
        prefs: Rc::clone(&prefs),
        presence,
        now_playing: RefCell::new(None),
    });

    wire_home(&window, &app);
    wire_collections(&window, &app);
    wire_settings(&window, &app);
    torrents::wire(&window, &app.torrents, &app.http);
    wire_reports(&window, &app);
    wire_editor(&window, &app);
    wire_channel_admin(&window, &app);
    wire_feed(&window, &app);
    wire_comments(&window, &app);
    wire_notifications(&window, &app);
    wire_people(&window, &app);
    wire_account(&window, &app);
    wire_release(&window, &app);
    let advance = wire_player(&window, &app);
    let status_timer = drive_status(&window, &app, advance);

    // Before anything is fetched: a restored session changes what the server
    // answers with, down to which episodes are marked watched.
    session::restore(&window, &app.account, &app.client, app.http.clone());
    bulletins::wire(&window, &app);

    // A release id on the command line opens straight into it; otherwise the
    // client starts where a client should, on something to choose from.
    match opening {
        Some(release_id) => {
            window.set_screen("release".into());
            release::load(
                &window,
                &app.release,
                Rc::clone(&app.client),
                app.http.clone(),
                release_id,
            );
        }
        None => home::open(&window, &app.home, Rc::clone(&app.client), app.http.clone()),
    }

    // Held for as long as the window runs: dropping the timer stops it.
    let _bell = notifications::start_polling(&window, &app.client);
    let _updates = update::wire(&window, app.http.clone(), &app.prefs);

    let result = window.run();
    drop(status_timer);
    app.torrents.borrow_mut().shutdown();
    result.context("running the event loop")
}

/// Everything the screens share.
///
/// Held behind one `Rc` because every callback wants some subset of it, and
/// threading eight handles through each one was turning every signature into a
/// list of its dependencies rather than a description of what it does.
struct App {
    client: Rc<Client>,
    http: reqwest::Client,
    torrents: Rc<RefCell<torrents::Settings>>,
    registry: Rc<Registry>,
    bridge: Rc<VideoBridge>,
    release: Rc<RefCell<ReleaseState>>,
    home: Rc<RefCell<HomeState>>,
    feed: Rc<RefCell<feed::FeedState>>,
    collections: Rc<RefCell<collections::CollectionsState>>,
    pending: Rc<RefCell<register::Pending>>,
    qr: Rc<RefCell<qr::State>>,
    email_change: Rc<RefCell<settings::EmailChange>>,
    reports: Rc<RefCell<reports::ReportState>>,
    standing: Rc<RefCell<standing::Standing>>,
    editor: Rc<RefCell<editor::EditorState>>,
    admin: Rc<RefCell<channel_admin::AdminState>>,
    came_from: RefCell<Option<CameFrom>>,
    comments: Rc<RefCell<comments::CommentsState>>,
    notifications: Rc<RefCell<notifications::NotificationsState>>,
    people: Rc<RefCell<people::PeopleState>>,
    queue: Rc<RefCell<downloads::Queue>>,
    account: Rc<RefCell<Session>>,
    /// The stream currently loaded, so the quality menu and the skip button
    /// act on what is playing rather than on what was resolved first.
    playing: Playing,
    /// The saved file currently open locally, with the load counter before it:
    /// the release stream it replaced must not show through as its progress.
    local_playback: RefCell<Option<(String, u64)>>,
    play_generation: Cell<u64>,
    torrent_start: RefCell<Option<TorrentStart>>,
    settings: Rc<Settings>,
    /// What is kept between runs, written whenever it changes.
    prefs: Rc<Cell<preferences::Preferences>>,
    /// What Discord is told is playing.
    presence: Rc<discord::Presence>,
    /// The title and episode on screen, for the presence; none when nothing
    /// was chosen, even if a stream is still being found or has failed.
    now_playing: RefCell<Option<NowPlaying>>,
}

/// The episode the viewer asked for, as Discord names it.
///
/// Kept apart from the player because it is known before the stream resolves,
/// and because mpv knows nothing of titles, voice-overs or release pages.
struct NowPlaying {
    title: String,
    /// "Серия 5 · AniLibria", already in the interface's language.
    line: String,
    /// The release's page on Anixart, for the button.
    url: Option<String>,
    /// The release's cover, for Discord to draw in place of the app's icon.
    poster: Option<String>,
    /// What the service says an episode lasts, for a clock that exists before
    /// mpv has read the file.
    duration: Option<Duration>,
}

/// Bring-up knobs, so a picture problem can be bisected without a rebuild.
///
/// Every one of these eliminated a suspect while the GL path was being brought
/// up; they stay because the next driver will raise the same questions.
fn player_config() -> PlayerConfig {
    PlayerConfig {
        hwdec: std::env::var("ANIRUST_HWDEC")
            .map(std::borrow::Cow::Owned)
            .unwrap_or(std::borrow::Cow::Borrowed(anirust_player::DEFAULT_HWDEC)),
        fbo_format: std::env::var("ANIRUST_FBO")
            .map(std::borrow::Cow::Owned)
            .ok()
            .or(Some(std::borrow::Cow::Borrowed(
                anirust_player::DEFAULT_FBO_FORMAT,
            ))),
        direct_rendering: std::env::var("ANIRUST_DR").as_deref() != Ok("no"),
        dither_depth: std::env::var("ANIRUST_DITHER")
            .ok()
            .and_then(|v| v.parse().ok()),
        dumb_mode: std::env::var("ANIRUST_DUMB").is_ok(),
        verbose_log: std::env::var("ANIRUST_MPV_LOG").is_ok(),
        ..PlayerConfig::default()
    }
}

/// The stream currently loaded, kept so the quality menu and the skip button
/// can act on what is playing rather than on what was resolved first.
type Playing = Rc<RefCell<Option<ActiveStream>>>;

struct ActiveStream {
    stream: ResolvedStream,
    source: String,
    torrent: Option<TorrentTracks>,
    /// The URL handed to mpv, how many files it had finished loading before
    /// that, and the episode it belongs to. A poll of the file this replaced
    /// must never be shown or written as this episode's progress.
    opened: String,
    file_loads_before: u64,
    episode: i32,
}

impl ActiveStream {
    fn owns(&self, status: &Status) -> bool {
        status_is_current(status, &self.opened, self.file_loads_before)
    }
}

fn status_is_current(status: &Status, opened: &str, file_loads_before: u64) -> bool {
    let same_path = status.path.as_deref().is_some_and(|path| {
        path == opened
            || ((path.contains('\\') || opened.contains('\\'))
                && path.replace('\\', "/") == opened.replace('\\', "/"))
    });
    status.loaded && status.file_loads > file_loads_before && same_path
}

struct TorrentTracks {
    quality: String,
    /// Keep a downloaded subtitle alive while mpv has the episode open.
    tracks: Arc<torrents::Tracks>,
}

struct TorrentStart {
    url: String,
    fallback: Option<WebStream>,
    resume: Option<Duration>,
    /// Recorded once when the chosen tracks are applied. `None` for a switch
    /// from an ordinary stream that already recorded this episode.
    history: Option<HistoryEntry>,
    file_loads: u64,
    load_failures: u64,
    opened_at: Instant,
    applying_tracks: bool,
    /// The viewer had paused the ordinary stream when this switch started.
    /// Pause again only after the file and its tracks are ready; pausing the
    /// open before mpv has read anything can leave the torrent unloaded.
    pause_after_load: bool,
}

struct HistoryEntry {
    release_id: i64,
    source_id: Option<i64>,
    position: i32,
}

impl App {
    fn invalidate_play(&self, window: &MainWindow) -> u64 {
        let generation = self.play_generation.get().wrapping_add(1);
        self.play_generation.set(generation);
        self.torrent_start.borrow_mut().take();
        self.playing.borrow_mut().take();
        self.local_playback.borrow_mut().take();
        self.settings.seek_resume.set(false);
        self.settings.seek_target.set(None);
        self.settings.seek_frame_mark.set(None);
        self.settings.seek_since.set(None);
        self.settings.pause_wanted.set(None);
        self.settings.reset_sync();
        window.set_source_label("".into());
        generation
    }

    fn torrent_request(&self, state: &ReleaseState, position: i32) -> Option<TorrentRequest> {
        let service = self.torrents.borrow().playback.clone()?;
        let release = state
            .release
            .as_ref()
            .filter(|release| release.id == state.release_id)?;
        let request = torrents::request(
            release,
            state.selected_dubber()?,
            state.episode_at(position)?,
        )?;
        Some((service, request))
    }
}

type TorrentRequest = (Arc<torrents::Service>, anirust_torrent::PrepareRequest);

// ---------------------------------------------------------------------------
// Account
// ---------------------------------------------------------------------------

fn wire_account(window: &MainWindow, app: &Rc<App>) {
    let weak = window.as_weak();
    let app = Rc::clone(app);
    window.on_submit_sign_in({
        let app = Rc::clone(&app);
        let weak = weak.clone();
        move || {
            let Some(window) = weak.upgrade() else { return };
            if window.get_sign_in_mode() != "sign-in" {
                register::submit(&register_context(&window, &app));
                return;
            }
            session::sign_in(
                &window,
                &app.account,
                Rc::clone(&app.client),
                app.http.clone(),
                window.get_login().trim().to_string(),
                window.get_password().to_string(),
            );
        }
    });

    window.on_resend_sign_in_code({
        let app = Rc::clone(&app);
        let weak = weak.clone();
        move || {
            let Some(window) = weak.upgrade() else { return };
            register::resend(&register_context(&window, &app));
        }
    });

    window.on_start_qr_sign_in({
        let app = Rc::clone(&app);
        let weak = weak.clone();
        move || {
            let Some(window) = weak.upgrade() else { return };
            qr::start(&qr::Context {
                window: &window,
                state: &app.qr,
                session: &app.account,
                client: &app.client,
                http: app.http.clone(),
            });
        }
    });

    window.on_stop_qr_sign_in({
        let app = Rc::clone(&app);
        move || qr::stop(&app.qr)
    });

    window.on_sign_out(move || {
        let Some(window) = weak.upgrade() else { return };
        session::sign_out(&window, &app.account, &app.client);
        clear_account_screens(&window, &app);
    });
}

/// Takes everything one account's pages left behind off the screen: the next
/// person to sign in must not meet it, even for the moment before a page
/// reads its own.
fn clear_account_screens(window: &MainWindow, app: &App) {
    qr::stop(&app.qr);
    *app.pending.borrow_mut() = Default::default();
    *app.people.borrow_mut() = Default::default();
    *app.notifications.borrow_mut() = Default::default();
    *app.email_change.borrow_mut() = Default::default();
    *app.admin.borrow_mut() = Default::default();
    *app.collections.borrow_mut() = Default::default();
    *app.reports.borrow_mut() = Default::default();
    *app.standing.borrow_mut() = Default::default();
    *app.editor.borrow_mut() = Default::default();
    *app.comments.borrow_mut() = Default::default();
    channel_admin::reset(window);
    window.set_admin_open(false);
    window.set_collection_picker_open(false);
    window.set_collection_open(false);
    window.set_collection_editor_open(false);
    window.set_collection_draft_title("".into());
    window.set_collection_draft_description("".into());
    window.set_collection_draft_private(false);
    window.set_results(Default::default());
    window.set_my_collection_titles(Default::default());
    window.set_report_open(false);
    window.set_report_reasons(Default::default());
    window.set_enforcements(Default::default());
    window.set_editor_open(false);
    window.set_editor_blocks(Default::default());
    window.set_editor_channels(Default::default());
    window.set_comments_open(false);
    window.set_comments(Default::default());
    feed::reset(window, &app.feed);
}

/// Puts what was chosen last time on screen, and keeps the file level with it.
///
/// The window is told twice over: once as the appearance itself, which is what
/// the colours are drawn from, and once as its position in the row the profile
/// screen offers, which is what that row lights up. Rust owns the order of
/// that row, so the two cannot drift apart.
fn wire_preferences(
    window: &MainWindow,
    held: &Rc<Cell<preferences::Preferences>>,
    presence: &Rc<discord::Presence>,
) {
    let preferences = held.get();
    show_language(window, preferences.language);
    // Nothing is see-through until the window exists and its compositor has
    // been asked: see `desktop::watch_glass`. A clear background on a surface
    // without alpha paints black, so the theme starts painted.
    window.set_native_glass(false);
    show_appearance(window, preferences.appearance);
    show_accent(window, preferences.accent);
    window.set_compositor_blur(preferences.compositor_blur);
    window.set_remember_player(preferences.player.remember);
    window.set_discord_available(presence.configured());
    window.set_discord_presence(preferences.discord_presence);

    window.on_select_language({
        let held = Rc::clone(held);
        let weak = window.as_weak();
        move |index| {
            let Some(window) = weak.upgrade() else { return };
            let mut preferences = held.get();
            preferences.language = preferences::Language::at(index);
            held.set(preferences);
            show_language(&window, preferences.language);
            preferences.save();
        }
    });
    window.set_ui_scale_choice(preferences.ui_scale.min(preferences::UI_SCALES.len() - 1) as i32);
    window.set_always_reduce_motion(preferences.always_reduce_motion);
    motion::apply(window);
    motion::watch(window);
    window.on_set_reduce_motion({
        let held = Rc::clone(held);
        let weak = window.as_weak();
        move |on| {
            let Some(window) = weak.upgrade() else { return };
            let mut preferences = held.get();
            preferences.always_reduce_motion = on;
            held.set(preferences);
            window.set_always_reduce_motion(on);
            motion::apply(&window);
            preferences.save();
        }
    });
    desktop::watch_window(window, {
        let held = Rc::clone(held);
        move || preferences::ui_scale_factor(held.get().ui_scale)
    });
    window.on_select_ui_scale({
        let held = Rc::clone(held);
        let weak = window.as_weak();
        move |index| {
            let Some(window) = weak.upgrade() else { return };
            let index = (index.max(0) as usize).min(preferences::UI_SCALES.len() - 1);
            let mut preferences = held.get();
            preferences.ui_scale = index;
            held.set(preferences);
            preferences.save();
            window.set_ui_scale_choice(index as i32);
            desktop::apply_ui_scale(window.window(), preferences::ui_scale_factor(index));
        }
    });

    window.on_select_accent({
        let held = Rc::clone(held);
        let weak = window.as_weak();
        move |index| {
            let Some(window) = weak.upgrade() else { return };
            let mut preferences = held.get();
            preferences.accent = preferences::Accent::at(index);
            held.set(preferences);
            show_accent(&window, preferences.accent);
            preferences.save();
        }
    });
    window.on_set_compositor_blur({
        let held = Rc::clone(held);
        let weak = window.as_weak();
        move |on| {
            let Some(window) = weak.upgrade() else { return };
            let mut preferences = held.get();
            if preferences.compositor_blur == on {
                return;
            }
            preferences.compositor_blur = on;
            held.set(preferences);
            window.set_compositor_blur(on);
            window.window().request_redraw();
            preferences.save();
        }
    });
    let held = Rc::clone(held);

    window.on_set_remember_player({
        let held = Rc::clone(&held);
        let weak = window.as_weak();
        move |on| {
            let Some(window) = weak.upgrade() else { return };
            let mut preferences = held.get();
            preferences.player.remember = on;
            held.set(preferences);
            window.set_remember_player(on);
            preferences.save();
        }
    });

    window.on_set_discord_presence({
        let held = Rc::clone(&held);
        let presence = Rc::clone(presence);
        let weak = window.as_weak();
        move |on| {
            let Some(window) = weak.upgrade() else { return };
            let mut preferences = held.get();
            preferences.discord_presence = on;
            held.set(preferences);
            window.set_discord_presence(on);
            presence.set_enabled(on);
            preferences.save();
        }
    });

    let weak = window.as_weak();
    window.on_select_appearance(move |index| {
        let Some(window) = weak.upgrade() else { return };
        let chosen = preferences::Appearance::at(index);

        let mut preferences = held.get();
        if preferences.appearance == chosen {
            return;
        }
        preferences.appearance = chosen;
        held.set(preferences);

        show_appearance(&window, chosen);
        preferences.save();
    });
}

fn show_accent(window: &MainWindow, chosen: preferences::Accent) {
    use preferences::Accent as Kept;
    window.set_accent(match chosen {
        Kept::Coral => Accent::Coral,
        Kept::Violet => Accent::Violet,
        Kept::Blue => Accent::Blue,
        Kept::Indigo => Accent::Indigo,
        Kept::Teal => Accent::Teal,
        Kept::Green => Accent::Green,
        Kept::Amber => Accent::Amber,
        Kept::Rose => Accent::Rose,
    });
    window.set_accent_index(chosen.index());
}

/// The interface's strings follow `lang` at once; what Rust writes into the
/// window reads it each time, so it follows from its next update.
fn show_language(window: &MainWindow, chosen: preferences::Language) {
    let russian = match chosen {
        preferences::Language::System => system_is_russian(),
        preferences::Language::Russian => true,
        preferences::Language::English => false,
    };
    window.set_lang(if russian { "ru" } else { "en" }.into());
    window.set_language_choice(chosen.index());
}

fn show_appearance(window: &MainWindow, chosen: preferences::Appearance) {
    window.set_appearance(match chosen {
        preferences::Appearance::System => Appearance::System,
        preferences::Appearance::Light => Appearance::Light,
        preferences::Appearance::Dark => Appearance::Dark,
        preferences::Appearance::Amoled => Appearance::Amoled,
        preferences::Appearance::Transparent => Appearance::Transparent,
    });
    window.set_appearance_choice(chosen.index());
}

// ---------------------------------------------------------------------------
// Browsing
// ---------------------------------------------------------------------------

/// What the comment thread needs to know about whoever is reading it.
fn viewer(app: &App) -> comments::Viewer {
    comments::Viewer {
        profile_id: app.account.borrow().id,
        http: app.http.clone(),
    }
}

/// A window callback that receives a row index and hands it on, if it is one.
macro_rules! on_row {
    ($window:expr, $app:expr, $setter:ident, |$w:ident, $a:ident, $i:ident| $body:expr) => {{
        let app = Rc::clone($app);
        let weak = $window.as_weak();
        $window.$setter(move |index| {
            let Some($w) = weak.upgrade() else { return };
            let Ok($i) = usize::try_from(index) else {
                return;
            };
            let $a = &app;
            $body;
        });
    }};
}

/// Opens someone's profile on the profile page, from anywhere.
fn open_person(window: &MainWindow, app: &App, id: i64) {
    // Where the profile was opened from, to go back to. Only the first
    // step away is kept: a friend of a friend's "back" goes to the screen
    // the first profile was opened from.
    if window.get_profile_is_mine() || !window.get_profile_can_go_back() {
        *app.came_from.borrow_mut() = Some(CameFrom {
            screen: window.get_screen(),
            destination: window.get_destination(),
            comments: window.get_comments_open(),
            notifications: window.get_notifications_open(),
        });
    }
    window.set_profile_can_go_back(true);
    window.set_comments_open(false);
    window.set_notifications_open(false);
    window.set_screen("home".into());
    if window.get_destination() != PROFILE_DESTINATION {
        window.set_destination(PROFILE_DESTINATION);
    }
    let me = app.account.borrow().id;
    people::open(window, &app.people, &app.client, app.http.clone(), me, id);
}

/// Where someone's profile was opened from.
struct CameFrom {
    screen: slint::SharedString,
    destination: i32,
    comments: bool,
    notifications: bool,
}

/// Back from someone's profile to where it was opened.
fn go_back_from_profile(window: &MainWindow, app: &App) {
    let Some(from) = app.came_from.borrow_mut().take() else {
        open_my_profile(window, app);
        return;
    };
    window.set_profile_can_go_back(false);
    people::back_to_mine(window, &app.people);
    // The rail is set directly: going through it would reload the tab and
    // lose what was on screen.
    window.set_destination(from.destination);
    window.set_screen(from.screen);
    window.set_comments_open(from.comments);
    window.set_notifications_open(from.notifications);
}

/// Back to the account's own profile, freshly read.
fn open_my_profile(window: &MainWindow, app: &App) {
    window.set_profile_can_go_back(false);
    app.came_from.borrow_mut().take();
    people::back_to_mine(window, &app.people);
    session::refresh_profile(
        window,
        &app.account,
        &app.people,
        &app.client,
        app.http.clone(),
    );
    people::load_requests(window, &app.people, &app.client, app.http.clone());
}

fn wire_people(window: &MainWindow, app: &Rc<App>) {
    window.on_profile_go_back({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move || {
            let Some(window) = weak.upgrade() else { return };
            go_back_from_profile(&window, &app);
        }
    });
    window.on_back_to_my_profile({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move || {
            let Some(window) = weak.upgrade() else { return };
            open_my_profile(&window, &app);
        }
    });
    window.on_friend_action({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move || {
            let Some(window) = weak.upgrade() else { return };
            people::friend_action(&window, &app.people, &app.client, app.http.clone());
        }
    });
    window.on_toggle_block({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move || {
            let Some(window) = weak.upgrade() else { return };
            people::toggle_block(&window, &app.people, &app.client, app.http.clone());
        }
    });
    on_row!(window, app, on_open_friend, |window, app, index| {
        if let Some(id) = people::friend_at(&app.people, index) {
            open_person(&window, app, id);
        }
    });
    on_row!(window, app, on_open_request, |window, app, index| {
        if let Some(id) = people::request_at(&app.people, index) {
            open_person(&window, app, id);
        }
    });
    window.on_answer_request({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move |index, accept| {
            let Some(window) = weak.upgrade() else { return };
            let Ok(index) = usize::try_from(index) else {
                return;
            };
            people::answer_request(
                &window,
                &app.people,
                &app.client,
                app.http.clone(),
                index,
                accept,
            );
        }
    });
    on_row!(window, app, on_open_comment_author, |window, app, index| {
        if let Some(id) = comments::author_at(&app.comments, index) {
            open_person(&window, app, id);
        }
    });
}

fn wire_notifications(window: &MainWindow, app: &Rc<App>) {
    window.on_open_notifications({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move || {
            let Some(window) = weak.upgrade() else { return };
            notifications::open(&window, &app.notifications, &app.client);
        }
    });
    window.on_close_notifications({
        let weak = window.as_weak();
        move || {
            if let Some(window) = weak.upgrade() {
                window.set_notifications_open(false);
            }
        }
    });
    window.on_select_notification_kind({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move |index| {
            let Some(window) = weak.upgrade() else { return };
            notifications::select_kind(&window, &app.notifications, &app.client, index);
        }
    });
    window.on_load_more_notifications({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move || {
            let Some(window) = weak.upgrade() else { return };
            notifications::load_more(&window, &app.notifications, &app.client);
        }
    });
    window.on_mark_notifications_seen({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move || {
            let Some(window) = weak.upgrade() else { return };
            notifications::mark_all_seen(&window, &app.notifications, &app.client);
        }
    });
    window.on_clear_notifications({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move || {
            let Some(window) = weak.upgrade() else { return };
            notifications::clear_all(&window, &app.notifications, &app.client);
        }
    });
    on_row!(window, app, on_delete_notification, |window, app, index| {
        notifications::delete(&window, &app.notifications, &app.client, index)
    });
    on_row!(window, app, on_open_notification, |window, app, index| {
        if let Some(id) = notifications::person_at(&app.notifications, index) {
            open_person(&window, app, id);
        } else if let Some(release_id) = notifications::release_at(&app.notifications, index) {
            window.set_notifications_open(false);
            window.set_screen("release".into());
            release::load(
                &window,
                &app.release,
                Rc::clone(&app.client),
                app.http.clone(),
                release_id,
            );
        }
    });
    window.on_flip_notify({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move |index| {
            let Some(window) = weak.upgrade() else { return };
            notifications::flip(&window, &app.client, index);
        }
    });
}

fn wire_comments(window: &MainWindow, app: &Rc<App>) {
    window.on_open_release_comments({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move || {
            let Some(window) = weak.upgrade() else { return };
            let found = app
                .release
                .borrow()
                .release
                .as_ref()
                .map(|r| (r.id, r.title().to_owned()));
            let Some((id, title)) = found else { return };
            window.set_comments_post_mode(false);
            window.set_comments_post_index(-1);
            window.set_comments_post_blocks(slint::ModelRc::new(
                slint::VecModel::<PostBlock>::default(),
            ));
            comments::open(
                &window,
                &app.comments,
                &app.client,
                viewer(&app),
                anirust_api::CommentTarget::Release,
                id,
                &title,
            );
        }
    });

    on_row!(window, app, on_open_post_comments, |window, app, index| {
        if let Some((id, title)) = feed::article_at(&app.feed, index) {
            window.set_comments_post_mode(true);
            window.set_comments_post_index(i32::try_from(index).unwrap_or(-1));
            window.set_comments_post_blocks(slint::ModelRc::new(
                slint::VecModel::<PostBlock>::default(),
            ));
            if let Some(post) = feed::drawn_post_at(&app.feed, index) {
                window.set_comments_post(post);
            }
            comments::open(
                &window,
                &app.comments,
                &app.client,
                viewer(app),
                anirust_api::CommentTarget::Article,
                id,
                &title,
            );

            // The feed carries a preview. Fetch the whole article for the
            // full-window view and put its text back into the card too.
            let api = (*app.client).clone();
            let feed = Rc::clone(&app.feed);
            let http = app.http.clone();
            let weak = window.as_weak();
            tasks::spawn(async move { api.article(id).await }, move |result| {
                let Ok(article) = result else {
                    tracing::debug!("the full post could not be loaded");
                    return;
                };
                let Some(window) = weak.upgrade() else { return };
                let text = article.plain_text();
                if let Some(mut post) = feed::drawn_post_at(&feed, index) {
                    post.text = text.as_str().into();
                    window.set_comments_post(post);
                }
                feed::set_post_text(&feed, index, &text);

                // Render the article's blocks in reading order: paragraphs
                // where they were written, pictures where they stood.
                let mut blocks: Vec<PostBlock> = Vec::new();
                let mut pictures: Vec<(usize, String)> = Vec::new();
                for block in &article.payload.blocks {
                    let text = block.plain_text();
                    if !text.trim().is_empty() {
                        blocks.push(PostBlock {
                            kind: 0,
                            text: text.into(),
                            image: slint::Image::default(),
                            loaded: false,
                            ratio: 0.0,
                        });
                    }
                    for (url, ratio) in block.media_refs() {
                        pictures.push((blocks.len(), url));
                        blocks.push(PostBlock {
                            kind: 1,
                            text: "".into(),
                            image: slint::Image::default(),
                            loaded: false,
                            ratio,
                        });
                    }
                }
                if blocks.is_empty() {
                    return;
                }
                let blocks = std::rc::Rc::new(slint::VecModel::from(blocks));
                window.set_comments_post_blocks(slint::ModelRc::from(std::rc::Rc::clone(&blocks)));
                for (at, url) in pictures {
                    let blocks = std::rc::Rc::clone(&blocks);
                    let http = http.clone();
                    tasks::spawn(tasks::fetch_image(http, url), move |result| {
                        let Ok(buffer) = result else { return };
                        if let Some(mut block) = blocks.row_data(at) {
                            block.image = slint::Image::from_rgba8(buffer);
                            block.loaded = true;
                            blocks.set_row_data(at, block);
                        }
                    });
                }
            });
        }
    });

    window.on_close_comments({
        let weak = window.as_weak();
        move || {
            if let Some(window) = weak.upgrade() {
                comments::close(&window);
            }
        }
    });

    window.on_select_comments_sort({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move |index| {
            let Some(window) = weak.upgrade() else { return };
            comments::select_sort(&window, &app.comments, &app.client, viewer(&app), index);
        }
    });

    window.on_load_more_comments({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move || {
            let Some(window) = weak.upgrade() else { return };
            comments::load_more(&window, &app.comments, &app.client, viewer(&app));
        }
    });

    window.on_send_comment({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move || {
            let Some(window) = weak.upgrade() else { return };
            comments::send(&window, &app.comments, &app.client, viewer(&app));
        }
    });

    window.on_cancel_comment_reply({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move || {
            let Some(window) = weak.upgrade() else { return };
            comments::cancel(&window, &app.comments);
        }
    });

    window.on_vote_comment({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move |index, vote| {
            let Some(window) = weak.upgrade() else { return };
            let Ok(index) = usize::try_from(index) else {
                return;
            };
            comments::vote(
                &window,
                &app.comments,
                &app.client,
                viewer(&app),
                index,
                vote,
            );
        }
    });

    on_row!(window, app, on_reply_to_comment, |window, app, index| {
        comments::reply(&window, &app.comments, index)
    });
    on_row!(window, app, on_edit_comment, |window, app, index| {
        comments::edit(&window, &app.comments, index)
    });
    on_row!(window, app, on_delete_comment, |window, app, index| {
        comments::delete(&window, &app.comments, &app.client, viewer(app), index)
    });
    on_row!(
        window,
        app,
        on_toggle_comment_replies,
        |window, app, index| {
            comments::toggle_replies(&window, &app.comments, &app.client, viewer(app), index)
        }
    );
    on_row!(window, app, on_reveal_comment, |window, app, index| {
        comments::reveal(&window, &app.comments, viewer(app), index)
    });
}

fn wire_feed(window: &MainWindow, app: &Rc<App>) {
    let weak = window.as_weak();

    window.on_select_feed_tab({
        let app = Rc::clone(app);
        let weak = weak.clone();
        move |index| {
            let Some(window) = weak.upgrade() else { return };
            feed::select_tab(
                &window,
                &app.feed,
                &app.client,
                app.http.clone(),
                app.account.borrow().authenticated,
                index,
            );
        }
    });

    window.on_vote_post({
        let app = Rc::clone(app);
        let weak = weak.clone();
        move |index, vote| {
            let Some(window) = weak.upgrade() else { return };
            if !app.client.is_authenticated() {
                window.set_sign_in_error("".into());
                window.set_show_sign_in(true);
                return;
            }
            feed::vote_post(&window, &app.feed, &app.client, index, vote);
        }
    });

    window.on_toggle_subscription({
        let app = Rc::clone(app);
        move |index| {
            let Some(window) = weak.upgrade() else { return };
            feed::toggle_subscription(&window, &app.feed, &app.client, index);
        }
    });

    on_row!(window, app, on_open_post_channel, |window, app, index| {
        feed::open_post_channel(&window, &app.feed, &app.client, app.http.clone(), index)
    });
    on_row!(window, app, on_open_channel, |window, app, index| {
        feed::open_listed_channel(&window, &app.feed, &app.client, app.http.clone(), index)
    });

    window.on_close_channel({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move || {
            let Some(window) = weak.upgrade() else { return };
            let signed_in = app.account.borrow().authenticated;
            feed::close_channel(&window, &app.feed, &app.client, app.http.clone(), signed_in);
        }
    });

    // Both act on a row, or on the open channel with -1.
    window.on_toggle_channel_subscription({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move |index| {
            let Some(window) = weak.upgrade() else { return };
            if !app.client.is_authenticated() {
                window.set_sign_in_error("".into());
                window.set_show_sign_in(true);
                return;
            }
            feed::toggle_channel_subscription(
                &window,
                &app.feed,
                &app.client,
                app.http.clone(),
                index,
            );
        }
    });
    window.on_toggle_channel_mute({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move |index| {
            let Some(window) = weak.upgrade() else { return };
            if !app.client.is_authenticated() {
                window.set_sign_in_error("".into());
                window.set_show_sign_in(true);
                return;
            }
            feed::toggle_channel_mute(&window, &app.feed, &app.client, app.http.clone(), index);
        }
    });
}

fn editor_context<'a>(window: &'a MainWindow, app: &'a App) -> editor::Context<'a> {
    editor::Context {
        window,
        state: &app.editor,
        client: &app.client,
        me: app.account.borrow().id,
    }
}

fn wire_editor(window: &MainWindow, app: &Rc<App>) {
    // Writing from the feed goes to the account's blog or a channel it runs;
    // from a channel's page, to that channel or as a suggestion to it.
    window.on_write_post({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move || {
            let Some(window) = weak.upgrade() else { return };
            let channel = feed::open_channel_whole(&app.feed);
            editor::open_new(&editor_context(&window, &app), channel);
        }
    });
    on_row!(window, app, on_edit_post, |window, app, index| {
        if let Some(article) = feed::post_at(&app.feed, index) {
            editor::open_edit(&editor_context(&window, app), &article);
        }
    });
    on_row!(window, app, on_pin_post, |window, app, index| {
        feed::toggle_pin(&window, &app.feed, &app.client, app.http.clone(), index)
    });
    on_row!(window, app, on_delete_post, |window, app, index| {
        feed::delete_post(&window, &app.feed, &app.client, index)
    });
    on_row!(
        window,
        app,
        on_editor_select_channel,
        |window, app, index| { editor::select_channel(&editor_context(&window, app), index) }
    );
    on_row!(window, app, on_editor_remove_block, |window, app, index| {
        editor::remove_block(&editor_context(&window, app), index)
    });
    {
        let app = Rc::clone(app);
        window.on_editor_set_text(move |index, text| {
            if let Ok(index) = usize::try_from(index) {
                editor::set_text(&app.editor, index, &text);
            }
        });
    }
    {
        let app = Rc::clone(app);
        window.on_editor_set_caption(move |index, text| {
            if let Ok(index) = usize::try_from(index) {
                editor::set_caption(&app.editor, index, &text);
            }
        });
    }
    {
        let app = Rc::clone(app);
        let weak = window.as_weak();
        window.on_editor_add_block(move |kind| {
            let Some(window) = weak.upgrade() else { return };
            editor::add_block(&editor_context(&window, &app), &kind);
        });
    }
    {
        let app = Rc::clone(app);
        let weak = window.as_weak();
        window.on_editor_move_block(move |index, delta| {
            let Some(window) = weak.upgrade() else { return };
            let Ok(index) = usize::try_from(index) else {
                return;
            };
            editor::move_block(&editor_context(&window, &app), index, delta);
        });
    }
    {
        let app = Rc::clone(app);
        let weak = window.as_weak();
        window.on_editor_publish(move || {
            let Some(window) = weak.upgrade() else { return };
            let again = Rc::clone(&app);
            editor::publish(&editor_context(&window, &app), move |window| {
                feed::reload(window, &again.feed, &again.client, again.http.clone(), true);
            });
        });
    }
}

fn admin_context<'a>(window: &'a MainWindow, app: &'a App) -> channel_admin::Context<'a> {
    channel_admin::Context {
        window,
        state: &app.admin,
        client: &app.client,
        http: app.http.clone(),
    }
}

/// A window callback that acts on the channel being run.
macro_rules! on_admin {
    ($window:expr, $app:expr, $setter:ident, |$cx:ident $(, $arg:ident)*| $body:expr) => {{
        let app = Rc::clone($app);
        let weak = $window.as_weak();
        $window.$setter(move |$($arg),*| {
            let Some(window) = weak.upgrade() else { return };
            let $cx = admin_context(&window, &app);
            $body;
        });
    }};
}

fn wire_channel_admin(window: &MainWindow, app: &Rc<App>) {
    {
        let app = Rc::clone(app);
        let weak = window.as_weak();
        window.on_manage_channel(move || {
            let Some(window) = weak.upgrade() else { return };
            if let Some(channel) = feed::open_channel_whole(&app.feed) {
                channel_admin::open(&admin_context(&window, &app), channel);
            }
        });
    }
    on_admin!(window, app, on_create_channel, |cx| channel_admin::create(
        &cx
    ));
    {
        let app = Rc::clone(app);
        let weak = window.as_weak();
        window.on_create_blog(move || {
            let Some(window) = weak.upgrade() else { return };
            let again = Rc::clone(&app);
            channel_admin::create_blog(&window, &app.client, move |window, blog| {
                feed::open_found_channel(
                    window,
                    &again.feed,
                    &again.client,
                    again.http.clone(),
                    blog,
                );
            });
        });
    }
    {
        let app = Rc::clone(app);
        let weak = window.as_weak();
        window.on_admin_save(move || {
            let Some(window) = weak.upgrade() else { return };
            let again = Rc::clone(&app);
            channel_admin::save(&admin_context(&window, &app), move |window, channel| {
                // The channel as it now is, on its own page.
                feed::open_found_channel(
                    window,
                    &again.feed,
                    &again.client,
                    again.http.clone(),
                    channel,
                );
            });
        });
    }
    on_admin!(window, app, on_admin_change_avatar, |cx| {
        channel_admin::change_picture(&cx, false)
    });
    on_admin!(window, app, on_admin_change_cover, |cx| {
        channel_admin::change_picture(&cx, true)
    });
    on_admin!(window, app, on_admin_delete_cover, |cx| {
        channel_admin::delete_cover(&cx)
    });
    on_admin!(window, app, on_admin_select_tab, |cx, tab| {
        channel_admin::select_tab(&cx, tab)
    });
    on_admin!(window, app, on_admin_search, |cx, query| {
        channel_admin::search(&cx, query.into())
    });
    on_admin!(window, app, on_admin_publish, |cx, index, signed| {
        if let Ok(index) = usize::try_from(index) {
            channel_admin::publish(&cx, index, signed);
        }
    });
    on_admin!(window, app, on_admin_reject, |cx, index| {
        if let Ok(index) = usize::try_from(index) {
            channel_admin::reject(&cx, index);
        }
    });
    on_admin!(window, app, on_admin_remove_admin, |cx, index| {
        if let Ok(index) = usize::try_from(index) {
            channel_admin::remove_admin(&cx, index);
        }
    });
    on_admin!(window, app, on_admin_make_admin, |cx, index| {
        if let Ok(index) = usize::try_from(index) {
            channel_admin::make_admin(&cx, index);
        }
    });
    on_admin!(window, app, on_admin_unblock, |cx, index| {
        if let Ok(index) = usize::try_from(index) {
            channel_admin::unblock(&cx, index);
        }
    });
    on_admin!(window, app, on_admin_block, |cx, index| {
        if let Ok(index) = usize::try_from(index) {
            channel_admin::block(&cx, index);
        }
    });
}

fn wire_reports(window: &MainWindow, app: &Rc<App>) {
    use anirust_api::{CommentTarget, ReportTarget};

    window.on_report({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move |kind, index| {
            let Some(window) = weak.upgrade() else { return };
            let row = usize::try_from(index).ok();
            let found: Option<(ReportTarget, i64, String)> = match kind.as_str() {
                "release" => app
                    .release
                    .borrow()
                    .release
                    .as_ref()
                    .map(|r| (ReportTarget::Release, r.id, r.title().to_owned())),
                "profile" => people::viewing(&app.people)
                    .map(|(id, login)| (ReportTarget::Profile, id, login)),
                "channel" => feed::open_channel_of(&app.feed)
                    .map(|(id, title)| (ReportTarget::Channel, id, title)),
                "collection" => collections::open_one(&app.collections)
                    .map(|(id, title, _)| (ReportTarget::Collection, id, title)),
                "post" => row
                    .and_then(|row| feed::article_at(&app.feed, row))
                    .map(|(id, title)| (ReportTarget::Article, id, title)),
                "comment" => row
                    .and_then(|row| comments::reportable_at(&app.comments, row))
                    .map(|(thread, id, text)| {
                        let target = match thread {
                            CommentTarget::Release => ReportTarget::ReleaseComment,
                            CommentTarget::Article => ReportTarget::ArticleComment,
                            CommentTarget::Collection => ReportTarget::CollectionComment,
                        };
                        (target, id, text)
                    }),
                _ => None,
            };
            if let Some((target, id, subject)) = found {
                reports::open(&window, &app.reports, &app.client, target, id, &subject);
            }
        }
    });

    window.on_send_report({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move |reason, message| {
            let Some(window) = weak.upgrade() else { return };
            let Ok(reason) = usize::try_from(reason) else {
                return;
            };
            reports::send(&window, &app.reports, &app.client, reason, message.into());
        }
    });
}

fn settings_context<'a>(window: &'a MainWindow, app: &'a App) -> settings::Context<'a> {
    settings::Context {
        window,
        email: &app.email_change,
        session: &app.account,
        people: &app.people,
        client: &app.client,
        http: app.http.clone(),
    }
}

/// A window callback that acts on the account's settings.
macro_rules! on_settings {
    ($window:expr, $app:expr, $setter:ident, |$cx:ident $(, $arg:ident)*| $body:expr) => {{
        let app = Rc::clone($app);
        let weak = $window.as_weak();
        $window.$setter(move |$($arg),*| {
            let Some(window) = weak.upgrade() else { return };
            let $cx = settings_context(&window, &app);
            $body;
        });
    }};
}

fn wire_settings(window: &MainWindow, app: &Rc<App>) {
    {
        let app = Rc::clone(app);
        let weak = window.as_weak();
        window.on_open_settings(move || {
            let Some(window) = weak.upgrade() else { return };
            settings::open(&settings_context(&window, &app));
            standing::load(&window, &app.standing, &app.client);
        });
    }
    {
        let app = Rc::clone(app);
        let weak = window.as_weak();
        window.on_appeal(move |index, message| {
            let Some(window) = weak.upgrade() else { return };
            let Ok(index) = usize::try_from(index) else {
                return;
            };
            standing::appeal(&window, &app.standing, &app.client, index, message.into());
        });
    }
    on_settings!(window, app, on_open_deletion, |cx| standing::open_deletion(
        cx.window, cx.client
    ));
    on_settings!(window, app, on_request_deletion, |cx, password| {
        standing::request(cx.window, cx.client, password.into())
    });
    on_settings!(window, app, on_cancel_deletion, |cx| standing::cancel(
        cx.window, cx.client
    ));
    on_settings!(window, app, on_change_avatar, |cx| settings::change_avatar(
        &cx
    ));
    on_settings!(window, app, on_delete_avatar, |cx| settings::delete_avatar(
        &cx
    ));
    on_settings!(window, app, on_save_status, |cx, status| {
        settings::save_status(&cx, status.into())
    });
    on_settings!(window, app, on_set_privacy, |cx, what, value| {
        settings::set_privacy(&cx, what, value)
    });
    on_settings!(window, app, on_toggle_incognito, |cx| {
        settings::toggle_incognito(&cx)
    });
    on_settings!(
        window,
        app,
        on_save_socials,
        |cx, vk, tg, inst, tt, discord| {
            settings::save_socials(
                &cx,
                [vk, tg, inst, tt, discord].map(|page| page.to_string()),
            )
        }
    );
    on_settings!(window, app, on_change_login, |cx, login| {
        settings::change_login(&cx, login.into())
    });
    on_settings!(window, app, on_change_password, |cx, current, new| {
        settings::change_password(&cx, current.into(), new.into())
    });
    on_settings!(
        window,
        app,
        on_change_email,
        |cx, current, password, new| {
            settings::change_email(&cx, current.into(), password.into(), new.into())
        }
    );
    on_settings!(window, app, on_verify_email, |cx, code| {
        settings::verify_email(&cx, code.into())
    });
    on_settings!(window, app, on_resend_email, |cx| settings::resend_email(
        &cx
    ));
    on_settings!(window, app, on_import_bookmarks, |cx| {
        bookmarks::import(cx.window, cx.client)
    });
    on_settings!(window, app, on_export_bookmarks, |cx| {
        bookmarks::export(cx.window, cx.client)
    });
}

fn register_context<'a>(window: &'a MainWindow, app: &'a App) -> register::Context<'a> {
    register::Context {
        window,
        pending: &app.pending,
        session: &app.account,
        client: &app.client,
        http: app.http.clone(),
    }
}

fn collections_context<'a>(window: &'a MainWindow, app: &'a App) -> collections::Context<'a> {
    collections::Context {
        window,
        state: &app.collections,
        home: &app.home,
        client: &app.client,
        http: app.http.clone(),
        me: if app.client.is_authenticated() {
            app.account.borrow().id
        } else {
            0
        },
    }
}

/// A window callback with no arguments that acts on collections.
macro_rules! on_collections {
    ($window:expr, $app:expr, $setter:ident, |$cx:ident| $body:expr) => {{
        let app = Rc::clone($app);
        let weak = $window.as_weak();
        $window.$setter(move || {
            let Some(window) = weak.upgrade() else { return };
            let $cx = collections_context(&window, &app);
            $body;
        });
    }};
}

fn wire_collections(window: &MainWindow, app: &Rc<App>) {
    on_collections!(window, app, on_close_collection, |cx| collections::close(
        &cx
    ));
    on_collections!(window, app, on_toggle_collection_favourite, |cx| {
        collections::toggle_favourite(&cx)
    });
    on_collections!(window, app, on_edit_collection, |cx| collections::edit(&cx));
    on_collections!(window, app, on_save_collection, |cx| collections::save(&cx));
    on_collections!(window, app, on_delete_collection, |cx| collections::delete(
        &cx
    ));
    on_collections!(window, app, on_change_collection_cover, |cx| {
        collections::change_cover(&cx)
    });

    window.on_open_collection_comments({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move || {
            let Some(window) = weak.upgrade() else { return };
            let Some((id, title, _)) = collections::open_one(&app.collections) else {
                return;
            };
            comments::open(
                &window,
                &app.comments,
                &app.client,
                viewer(&app),
                anirust_api::CommentTarget::Collection,
                id,
                &title,
            );
        }
    });

    window.on_open_collection_creator({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move || {
            let Some(window) = weak.upgrade() else { return };
            if let Some((_, _, creator)) = collections::open_one(&app.collections) {
                open_person(&window, &app, creator);
            }
        }
    });

    // From a release's page the new collection starts with that release.
    window.on_new_collection({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move |with_release| {
            let Some(window) = weak.upgrade() else { return };
            let first = if with_release >= 0 {
                app.release.borrow().release.as_ref().map(|r| r.id)
            } else {
                None
            };
            collections::create(&collections_context(&window, &app), first);
        }
    });

    window.on_add_to_collection({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move || {
            let Some(window) = weak.upgrade() else { return };
            let Some(id) = app.release.borrow().release.as_ref().map(|r| r.id) else {
                return;
            };
            collections::pick_for(&collections_context(&window, &app), id);
        }
    });

    window.on_pick_collection({
        let app = Rc::clone(app);
        let weak = window.as_weak();
        move |index| {
            let Some(window) = weak.upgrade() else { return };
            let Ok(index) = usize::try_from(index) else {
                return;
            };
            collections::pick(&collections_context(&window, &app), index);
        }
    });
}

fn wire_home(window: &MainWindow, app: &Rc<App>) {
    window.on_retry_results({
        let weak = window.as_weak();
        let app = Rc::clone(app);
        move || {
            let Some(window) = weak.upgrade() else { return };
            home::retry(&window, &app.home, &app.client, app.http.clone());
        }
    });
    let weak = window.as_weak();

    window.on_load_more_results({
        let app = Rc::clone(app);
        let weak = weak.clone();
        move || {
            let Some(window) = weak.upgrade() else { return };
            home::load_more(&window, &app.home, &app.client, app.http.clone());
        }
    });

    on_row!(window, app, on_open_found_person, |window, app, index| {
        let found = app.home.borrow().found_person(index);
        if let Some(id) = found {
            open_person(&window, app, id);
        }
    });

    // A channel opens on the feed, which is where channels live.
    on_row!(window, app, on_open_found_channel, |window, app, index| {
        let found = app.home.borrow().found_channel(index);
        if let Some(channel) = found {
            window.set_screen("home".into());
            home::select_destination(
                &window,
                &app.home,
                Rc::clone(&app.client),
                app.http.clone(),
                FEED_DESTINATION as usize,
            );
            feed::open_found_channel(&window, &app.feed, &app.client, app.http.clone(), channel);
        }
    });

    window.on_search({
        let app = Rc::clone(app);
        let weak = weak.clone();
        move |query| {
            let Some(window) = weak.upgrade() else { return };
            home::search(
                &window,
                &app.home,
                Rc::clone(&app.client),
                app.http.clone(),
                query.to_string(),
            );
        }
    });

    {
        let queue = app.queue.borrow();
        window.set_enhance_can_upscale(queue.can_upscale);
        window.set_enhance_can_generate(queue.can_generate);
    }
    downloads::show(window, &app.queue);
    window.on_play_download({
        let app = Rc::clone(app);
        let weak = weak.clone();
        move |index| {
            let Some(window) = weak.upgrade() else { return };
            let Some(downloads::SavedPlayback {
                path,
                title,
                episode,
                poster,
            }) = usize::try_from(index)
                .ok()
                .and_then(|index| downloads::saved_episode(&app.queue, index))
            else {
                return;
            };

            let source = std::path::absolute(&path)
                .ok()
                .filter(|path| path.is_file() && std::fs::File::open(path).is_ok())
                .and_then(|path| path.into_os_string().into_string().ok())
                .map(MediaSource::new);

            let status = app.bridge.player().status();
            let load_failures = status.load_failures;
            let file_loads_before = status.file_loads;
            let opened = source.as_ref().map(|source| source.url.clone());
            let started = source.is_some_and(|source| app.bridge.play(source).is_ok());
            if !started {
                tracing::warn!(path = %path.display(), "could not open saved episode");
                window.set_download_playback_error(true);
                return;
            }

            app.invalidate_play(&window);
            *app.local_playback.borrow_mut() = opened.map(|url| (url, file_loads_before));
            app.bridge
                .player()
                .later("start the saved episode", |player| player.set_paused(false));
            app.settings.local_load_failures.set(load_failures);
            app.settings.tracks_stale.set(true);
            window.set_download_playback_error(false);
            window.set_current_episode(0);
            window.set_has_previous(false);
            window.set_has_next(false);
            window.set_has_skip(false);
            window.set_has_video(false);
            window.set_paused(false);
            window.set_position_text("0:00".into());
            window.set_duration_text("--:--".into());
            window.set_progress(0.0);
            window.set_buffered(0.0);
            window.set_quality_label("".into());
            window.set_hint("".into());
            window.set_qualities(slint::ModelRc::default());
            window.set_player_sheet("".into());
            *app.now_playing.borrow_mut() = Some(NowPlaying {
                title: title.clone(),
                line: format!(
                    "{} {episode}",
                    if window.get_lang() == "ru" {
                        "Серия"
                    } else {
                        "Episode"
                    }
                ),
                url: None,
                poster,
                duration: None,
            });
            window.set_episode_label(episode.into());
            window.set_local_playback_title(title.into());
            window.set_state("loading".into());
            window.set_playing(true);
            window.set_screen("local-playback".into());
        }
    });
    let profiles = anirust_player::enhance::Profile::ALL;
    window.set_enhance_profile(app.prefs.get().enhancement_profile() as i32);
    window.on_enhance_download({
        let app = Rc::clone(app);
        let weak = weak.clone();
        move |index, resolution, rate, profile, network| {
            let Some(window) = weak.upgrade() else { return };
            let profile = profiles[(profile.max(0) as usize).min(profiles.len() - 1)];
            let mut prefs = app.prefs.get();
            if prefs.enhancement_profile() != profile {
                prefs.set_enhancement_profile(profile);
                app.prefs.set(prefs);
                prefs.save();
            }
            window.set_enhance_profile(profile as i32);
            let choice = enhance::Choice {
                profile,
                resolution: enhance::Resolution::ALL[resolution.clamp(0, 3) as usize],
                rate: rate.clamp(0, 4) as usize,
                display_millihz: desktop::refresh_rate(window.window())
                    .map_or(0, |hz| (hz * 1000.0).round() as u32),
                // Whatever the dialog was left on, not the global setting: a
                // single file may deserve the sharper network even where the
                // player runs the lighter one.
                network: UpscaleNetwork::at(network.max(0) as usize),
            };
            downloads::enhance(&window, &app.queue, index.max(0) as usize, choice);
        }
    });
    window.on_stop_enhance({
        let app = Rc::clone(app);
        let weak = weak.clone();
        move |index| {
            let Some(window) = weak.upgrade() else { return };
            downloads::stop_enhance(&window, &app.queue, index.max(0) as usize);
        }
    });

    window.on_delete_download({
        let app = Rc::clone(app);
        let weak = weak.clone();
        move |index, path| {
            let Some(window) = weak.upgrade() else {
                return false;
            };
            usize::try_from(index).is_ok_and(|index| {
                downloads::remove_saved(&window, &app.queue, index, path.as_str())
            })
        }
    });

    window.on_clear_finished_downloads({
        let app = Rc::clone(app);
        let weak = weak.clone();
        move || {
            let Some(window) = weak.upgrade() else { return };
            downloads::clear_finished(&window, &app.queue);
        }
    });

    window.on_select_destination({
        let app = Rc::clone(app);
        let weak = weak.clone();
        move |index| {
            let Some(window) = weak.upgrade() else { return };
            home::select_destination(
                &window,
                &app.home,
                Rc::clone(&app.client),
                app.http.clone(),
                index.max(0) as usize,
            );
            // The profile is not a grid, so nothing above fetches anything for
            // it. What it shows goes stale as soon as an episode is watched.
            if index == PROFILE_DESTINATION {
                // The rail always means the account's own profile; someone
                // else's is reached from their name, not from here.
                people::back_to_mine(&window, &app.people);
                window.set_profile_can_go_back(false);
                app.came_from.borrow_mut().take();
                people::load_requests(&window, &app.people, &app.client, app.http.clone());
                session::refresh_profile(
                    &window,
                    &app.account,
                    &app.people,
                    &app.client,
                    app.http.clone(),
                );
                notifications::load_switches(&window, &app.client);
                session::load_recent(
                    &window,
                    &app.account,
                    Rc::clone(&app.client),
                    app.http.clone(),
                );
            }
            if index == SETTINGS_DESTINATION {
                notifications::load_switches(&window, &app.client);
            }
            if index == FEED_DESTINATION {
                feed::open(
                    &window,
                    &app.feed,
                    &app.client,
                    app.http.clone(),
                    app.account.borrow().authenticated,
                );
            }
        }
    });

    window.on_select_tab({
        let app = Rc::clone(app);
        let weak = weak.clone();
        move |index| {
            let Some(window) = weak.upgrade() else { return };
            home::select_tab(
                &window,
                &app.home,
                Rc::clone(&app.client),
                app.http.clone(),
                index.max(0) as usize,
            );
        }
    });

    window.on_open_recent({
        let app = Rc::clone(app);
        let weak = weak.clone();
        move |index| {
            let Some(window) = weak.upgrade() else { return };
            let Some(release_id) = app
                .account
                .borrow()
                .recent_at(index.max(0) as usize)
                .map(|release| release.id)
            else {
                return;
            };

            window.set_screen("release".into());
            release::load(
                &window,
                &app.release,
                Rc::clone(&app.client),
                app.http.clone(),
                release_id,
            );
        }
    });

    window.on_remove_recent({
        let app = Rc::clone(app);
        let weak = weak.clone();
        move |index| {
            let Some(window) = weak.upgrade() else { return };
            let Ok(index) = usize::try_from(index) else {
                return;
            };
            session::remove_recent(
                &window,
                &app.account,
                Rc::clone(&app.client),
                app.http.clone(),
                index,
            );
        }
    });

    window.on_open_list({
        let app = Rc::clone(app);
        let weak = weak.clone();
        move |index| {
            let Some(window) = weak.upgrade() else { return };
            home::open_list(
                &window,
                &app.home,
                Rc::clone(&app.client),
                app.http.clone(),
                index.max(0) as usize,
            );
        }
    });

    window.on_open_random({
        let app = Rc::clone(app);
        let weak = weak.clone();
        move || {
            let Some(window) = weak.upgrade() else { return };
            let api = (*app.client).clone();
            let app = Rc::clone(&app);
            let weak = window.as_weak();
            tasks::spawn(
                async move { api.random_release(false).await },
                move |found| {
                    let Some(window) = weak.upgrade() else { return };
                    match found {
                        Ok(release) if release.id > 0 => {
                            window.set_screen("release".into());
                            release::load(
                                &window,
                                &app.release,
                                Rc::clone(&app.client),
                                app.http.clone(),
                                release.id,
                            );
                        }
                        Ok(_) => tracing::warn!("the service offered no random release"),
                        Err(error) => tracing::warn!(%error, "no random release"),
                    }
                },
            );
        }
    });

    window.on_select_genre({
        let app = Rc::clone(app);
        let weak = weak.clone();
        move |index| {
            let Some(window) = weak.upgrade() else { return };
            home::select_genre(
                &window,
                &app.home,
                Rc::clone(&app.client),
                app.http.clone(),
                index.max(0) as usize,
            );
        }
    });

    let app = Rc::clone(app);
    window.on_open_release(move |index| {
        let Some(window) = weak.upgrade() else { return };
        // A grid of collections opens the collection instead.
        let collection = app
            .home
            .borrow()
            .collection_at(index.max(0) as usize)
            .cloned();
        if let Some(collection) = collection {
            collections::open(&collections_context(&window, &app), collection);
            return;
        }
        let Some(release_id) = app
            .home
            .borrow()
            .release_at(index.max(0) as usize)
            .map(|release| release.id)
        else {
            return;
        };

        window.set_screen("release".into());
        release::load(
            &window,
            &app.release,
            Rc::clone(&app.client),
            app.http.clone(),
            release_id,
        );
    });
}

// ---------------------------------------------------------------------------
// Release screen
// ---------------------------------------------------------------------------

fn wire_release(window: &MainWindow, app: &Rc<App>) {
    let weak = window.as_weak();

    window.on_retry_release({
        let app = Rc::clone(app);
        let weak = weak.clone();
        move || {
            let Some(window) = weak.upgrade() else { return };
            let (id, dubber, source) = {
                let state = app.release.borrow();
                (state.release_id, state.dubber, state.source)
            };
            match window.get_release_load_error().as_str() {
                "release" => release::load(
                    &window,
                    &app.release,
                    Rc::clone(&app.client),
                    app.http.clone(),
                    id,
                ),
                "dubbers" => release::load_dubbers(&window, &app.release, Rc::clone(&app.client)),
                "sources" => window.invoke_select_dubber(dubber as i32),
                "episodes" => window.invoke_select_source(source as i32),
                _ => {}
            }
        }
    });

    window.on_prefetch_torrent({
        let app = Rc::clone(app);
        let weak = weak.clone();
        move || {
            let Some(window) = weak.upgrade() else { return };
            if window.get_screen() != "release" || window.get_playing() {
                return;
            }
            let state = app.release.borrow();
            let resume = state.resume_position();
            let position = (resume > 0)
                .then_some(resume)
                .or_else(|| state.episodes.iter().map(|episode| episode.position).min());
            if let Some((service, request)) =
                position.and_then(|position| app.torrent_request(&state, position))
            {
                service.warm(request);
            }
        }
    });

    window.on_select_dubber({
        let app = Rc::clone(app);
        let weak = weak.clone();
        move |index| {
            let Some(window) = weak.upgrade() else { return };
            release::select_dubber(
                &window,
                &app.release,
                Rc::clone(&app.client),
                index.max(0) as usize,
                keep_playing(&window, &app),
            );
        }
    });

    window.on_select_source({
        let app = Rc::clone(app);
        let weak = weak.clone();
        move |index| {
            let Some(window) = weak.upgrade() else { return };
            release::select_source(
                &window,
                &app.release,
                Rc::clone(&app.client),
                index.max(0) as usize,
                keep_playing(&window, &app),
            );
        }
    });

    window.on_play_episode({
        let app = Rc::clone(app);
        let weak = weak.clone();
        move |position| {
            let Some(window) = weak.upgrade() else { return };
            play(&window, &app, position);
        }
    });

    window.on_download_episode({
        let app = Rc::clone(app);
        let weak = weak.clone();
        move |position| {
            let Some(window) = weak.upgrade() else { return };
            let job = {
                let state = app.release.borrow();
                let Some(episode) = state.episode_at(position) else {
                    return;
                };
                downloads::Job {
                    release: state
                        .release
                        .as_ref()
                        .map(|r| r.title().to_owned())
                        .unwrap_or_default(),
                    poster: state.release.as_ref().and_then(release_poster),
                    position,
                    dubber: state
                        .selected_dubber()
                        .map(|d| d.name.clone())
                        .unwrap_or_default(),
                    url: episode.url.clone(),
                }
            };
            downloads::enqueue(&window, &app.queue, &app.registry, &app.http, job);
        }
    });

    let app = Rc::clone(app);
    window.on_set_release_list({
        let app = Rc::clone(&app);
        let weak = window.as_weak();
        move |index| {
            let Some(window) = weak.upgrade() else { return };
            release::set_list(&window, &app.release, &app.client, index);
        }
    });

    window.on_toggle_release_favourite({
        let app = Rc::clone(&app);
        let weak = window.as_weak();
        move || {
            let Some(window) = weak.upgrade() else { return };
            release::toggle_favourite(&window, &app.release, &app.client);
        }
    });

    window.on_set_release_vote({
        let app = Rc::clone(&app);
        let weak = window.as_weak();
        move |stars| {
            let Some(window) = weak.upgrade() else { return };
            release::set_vote(&window, &app.release, &app.client, stars);
        }
    });

    window.on_open_franchise({
        let app = Rc::clone(&app);
        let weak = window.as_weak();
        move || {
            let Some(window) = weak.upgrade() else { return };
            release::open_franchise(&window, &app.release, &app.client, app.http.clone());
        }
    });

    window.on_open_franchise_item({
        let app = Rc::clone(&app);
        let weak = window.as_weak();
        move |index| {
            let Some(window) = weak.upgrade() else { return };
            let Some(release_id) = usize::try_from(index)
                .ok()
                .and_then(|at| release::franchise_at(&app.release, at))
            else {
                return;
            };
            window.set_franchise_open(false);
            release::load(
                &window,
                &app.release,
                Rc::clone(&app.client),
                app.http.clone(),
                release_id,
            );
        }
    });

    window.on_open_related({
        let app = Rc::clone(&app);
        let weak = window.as_weak();
        move |index| {
            let Some(window) = weak.upgrade() else { return };
            let Some(release_id) = usize::try_from(index)
                .ok()
                .and_then(|at| app.release.borrow().related.get(at).map(|r| r.id))
            else {
                return;
            };
            release::load(
                &window,
                &app.release,
                Rc::clone(&app.client),
                app.http.clone(),
                release_id,
            );
        }
    });

    window.on_open_video({
        let app = Rc::clone(&app);
        move |index| {
            if let Ok(index) = usize::try_from(index) {
                release::open_video(&app.release, index);
            }
        }
    });

    window.on_open_platform({
        let app = Rc::clone(&app);
        move |index| {
            let url = usize::try_from(index)
                .ok()
                .and_then(|at| app.release.borrow().platforms.get(at).cloned());
            if let Some(url) = url {
                release::open_in_browser(&url);
            }
        }
    });

    window.on_toggle_dubber_pin({
        let app = Rc::clone(&app);
        let weak = window.as_weak();
        move || {
            let Some(window) = weak.upgrade() else { return };
            // Pinning is the account's, so without one it is a reason to sign
            // in rather than a click that does nothing.
            if !app.client.is_authenticated() {
                window.set_sign_in_error("".into());
                window.set_show_sign_in(true);
                return;
            }
            release::toggle_pin(&window, &app.release, &app.client);
        }
    });

    window.on_toggle_watched({
        let app = Rc::clone(&app);
        let weak = window.as_weak();
        move |position| {
            let Some(window) = weak.upgrade() else { return };
            release::toggle_watched(&window, &app.release, &app.client, position);
        }
    });

    window.on_toggle_all_watched({
        let app = Rc::clone(&app);
        let weak = window.as_weak();
        move || {
            let Some(window) = weak.upgrade() else { return };
            release::toggle_all_watched(&window, &app.release, &app.client);
        }
    });

    window.on_go_back(move || {
        let Some(window) = weak.upgrade() else { return };
        // Leaving the release leaves its episode: a player decoding behind a
        // screen nobody watches holds its frames, its buffer and the network
        // for nothing.
        if window.get_playing() {
            window.invoke_close_player();
        }
        window.set_screen("home".into());
        // Opened straight into a release from the command line, the browsing
        // screen behind it was never filled. Going back to an empty grid would
        // be a dead end.
        if app.home.borrow().releases.is_empty() {
            home::open(&window, &app.home, Rc::clone(&app.client), app.http.clone());
        }
    });
}

/// What to do once another voice-over's or source's episodes have arrived,
/// when one of this release's episodes is playing: the same episode in it,
/// from where the picture was.
///
/// The old voice-over stops at once, not when the new list arrives: hearing
/// the voice just switched away from for another second or two reads as the
/// switch not having worked.
fn keep_playing(window: &MainWindow, app: &Rc<App>) -> Option<release::Then> {
    let position = window.get_current_episode();
    if !window.get_playing() || position <= 0 {
        return None;
    }
    let player = app.bridge.player();
    let status = player.status();
    let at = app
        .playing
        .borrow()
        .as_ref()
        .filter(|active| active.episode == position && active.owns(&status))
        .and(status.position)
        .filter(|at| !at.is_zero());
    app.bridge.stop();
    let generation = app.invalidate_play(window);
    window.set_state("loading".into());

    let app = Rc::clone(app);
    Some(Box::new(move |window: &MainWindow| {
        // The viewer may have closed the player, or picked another episode,
        // while the list was on its way.
        if !window.get_playing() || app.play_generation.get() != generation {
            return;
        }
        if app.release.borrow().episode_at(position).is_some() {
            play_at(window, &app, position, at);
        } else {
            window.invoke_close_player();
            let line = if window.get_lang() == "ru" {
                format!("В этой озвучке нет серии {position}")
            } else {
                format!("This voice-over has no episode {position}")
            };
            show_hint(window, line);
        }
    }))
}

/// Plays an episode from where it was left off, if it was.
fn play(window: &MainWindow, app: &Rc<App>, position: i32) {
    let resume = {
        let state = app.release.borrow();
        state
            .episode_at(position)
            .and_then(|episode| state.resume_of(episode))
    };
    play_at(window, app, position, resume);
}

/// Resolves an episode and hands it to the player, starting at `resume`.
///
/// The selected source is tried first and the rest of the release after it.
/// One host failing is routine rather than exceptional — Kodik answers `500`
/// for stretches at a time and carries most of the catalogue — so giving up on
/// the first failure would present a temporary outage as a broken client.
fn play_at(window: &MainWindow, app: &Rc<App>, position: i32, resume: Option<Duration>) {
    let (attempt, torrent, dubber, index, title, release_id, duration, poster) = {
        let state = app.release.borrow();
        if state.episode_at(position).is_none() {
            tracing::warn!(position, "no such episode in this source");
            return;
        }
        let Some(attempt) = Attempt::for_episode(&state, position) else {
            tracing::warn!(position, "no voice-over selected");
            return;
        };
        (
            attempt,
            app.torrent_request(&state, position),
            state.selected_dubber().map(|d| d.name.clone()),
            state.index_of(position).unwrap_or_default(),
            state
                .release
                .as_ref()
                .map(|release| release.title().to_owned())
                .unwrap_or_default(),
            state.release_id,
            state.release.as_ref().and_then(|release| {
                u64::try_from(release.duration)
                    .ok()
                    .filter(|minutes| *minutes > 0)
                    .map(|minutes| Duration::from_secs(minutes * 60))
            }),
            state.release.as_ref().and_then(release_poster),
        )
    };

    let was_playing = app.playing.borrow().is_some();
    let generation = app.invalidate_play(window);
    if was_playing {
        // Stepping to another episode must stop the one on screen now. The
        // next stream can take seconds to prepare, and leaving the old file
        // playing through that reads as a button that did nothing.
        app.bridge.stop();
    }
    // `pause` belongs to mpv, not to a file: without clearing it, a new
    // episode inherits a pause (or the paused seek of the last one) and sits
    // still once it finishes loading.
    app.bridge
        .player()
        .later("start the new episode", |player| player.set_paused(false));

    // Discord is told before the stream resolves, as the viewer already chose
    // what to watch: a status that only appears ten seconds later reads as a
    // click that did not work.
    {
        let russian = window.get_lang() == "ru";
        let episode = if russian { "Серия" } else { "Episode" };
        let line = match &dubber {
            Some(name) => format!("{episode} {position} · {name}"),
            None => format!("{episode} {position}"),
        };
        *app.now_playing.borrow_mut() = Some(NowPlaying {
            title: if title.is_empty() {
                "AniRust".to_owned()
            } else {
                title
            },
            line,
            url: discord::release_url(release_id),
            poster,
            duration,
        });
    }

    window.set_current_episode(position);
    window.set_current_index(index as i32);
    window.set_episode_label(match &dubber {
        Some(name) => format!("{position} - {name}").into(),
        None => position.to_string().into(),
    });
    show_neighbours(window, &app.release, position);

    // The picture area is handed over before the stream resolves: resolution
    // goes through a CDN that can take tens of seconds just to accept a
    // connection, and the viewer should watch that happen in the player rather
    // than on a screen that appears to have ignored the click.
    window.set_has_video(false);
    window.set_paused(false);
    window.set_state("loading".into());
    window.set_qualities(slint::ModelRc::new(slint::VecModel::from(Vec::<
        slint::SharedString,
    >::new())));
    window.set_has_skip(false);
    window.set_episode_failed(false);
    window.set_position_text("0:00".into());
    window.set_duration_text("--:--".into());
    window.set_progress(0.0);
    window.set_buffered(0.0);
    window.set_quality_label("—".into());
    window.set_playing(true);

    let weak = window.as_weak();
    let api = (*app.client).clone();
    let resolver = (*app.registry).clone();
    let http = app.http.clone();
    let history = HistoryEntry {
        release_id,
        source_id: attempt.selected_source_id,
        position,
    };
    let torrent_service = torrent.as_ref().map(|(service, _)| Arc::clone(service));
    // A click often arrives before the prefetch has finished. Keep the same
    // request so that a torrent which becomes ready while the ordinary
    // stream is playing can still take over, instead of being only a cache
    // entry for a replay nobody makes.
    let late_torrent = torrent.clone();
    let app = Rc::clone(app);

    tasks::spawn(
        async move {
            attempt
                .resolve_playback(&api, &resolver, &http, torrent)
                .await
        },
        move |(stream, torrent)| {
            let Some(window) = weak.upgrade() else { return };
            let had_torrent = torrent.is_some();
            tracing::debug!(
                had_torrent,
                late = late_torrent.is_some(),
                resume = resume.map(|at| at.as_secs()),
                "resolved the episode for playback"
            );

            // The viewer may have stepped on while this was in flight; what
            // came back is then for an episode nobody is waiting for.
            if window.get_screen() != "release" || app.play_generation.get() != generation {
                tracing::debug!(position, "discarding a stream for a superseded episode");
                return;
            }

            // A settings change may have replaced the service during lookup.
            if let Some(torrent) = torrent
                && torrent_service
                    .as_ref()
                    .zip(app.torrents.borrow().playback.as_ref())
                    .is_some_and(|(previous, current)| Arc::ptr_eq(previous, current))
            {
                let status = app.bridge.player().status();
                let url = torrent.stream.variants[0].url.clone();
                let active = ActiveStream {
                    stream: torrent.stream,
                    source: "TorrServer".to_owned(),
                    torrent: Some(TorrentTracks {
                        quality: torrent.quality,
                        tracks: Arc::new(torrent.tracks),
                    }),
                    opened: String::new(),
                    file_loads_before: 0,
                    episode: position,
                };
                if let Err(error) = start(&window, &app, active, resume) {
                    tracing::debug!(%error, "could not open TorrServer stream");
                } else {
                    *app.torrent_start.borrow_mut() = Some(TorrentStart {
                        url,
                        fallback: stream.ok(),
                        resume,
                        history: Some(history),
                        file_loads: status.file_loads,
                        load_failures: status.load_failures,
                        opened_at: Instant::now(),
                        applying_tracks: false,
                        pause_after_load: false,
                    });
                    prefetch_next(&app, position);
                    return;
                }
            }
            if start_web(&window, &app, stream, resume) {
                history.record(&app.client);
                if !had_torrent && let Some(torrent) = late_torrent {
                    spawn_late_torrent(
                        &window,
                        &app,
                        torrent,
                        generation,
                        position,
                        resume,
                        Instant::now(),
                    );
                }
                prefetch_next(&app, position);
            }
        },
    );
}

/// A torrent that was still probing when the ordinary stream started. If it
/// is ready while the episode is still near its beginning, open it at the
/// current position and keep the ordinary stream as the fallback.
fn spawn_late_torrent(
    window: &MainWindow,
    app: &Rc<App>,
    torrent: TorrentRequest,
    generation: u64,
    position: i32,
    resume: Option<Duration>,
    started_at: Instant,
) {
    let (service, request) = torrent;
    let weak = window.as_weak();
    let app = Rc::clone(app);
    let http = app.http.clone();
    tracing::debug!(position, "waiting for a late torrent");
    tasks::spawn(
        async move {
            let prepared = service.prepare(request).await?;
            torrents::Playback::from_prepared(&http, prepared)
                .await
                .ok()
        },
        move |playback| {
            let Some(playback) = playback else {
                tracing::debug!(position, "the late torrent did not become playable");
                return;
            };
            tracing::debug!(position, "the late torrent is ready");
            let Some(window) = weak.upgrade() else { return };
            if app.play_generation.get() != generation
                || window.get_screen() != "release"
                || !window.get_playing()
                || position != window.get_current_episode()
            {
                tracing::debug!(
                    position,
                    generation,
                    current = app.play_generation.get(),
                    episode = window.get_current_episode(),
                    "the late torrent belongs to a playback that is gone"
                );
                return;
            }

            let status = app.bridge.player().status();
            tracing::debug!(
                position,
                at = status.position.map(|at| at.as_secs()),
                state = ?status.state,
                "late torrent status"
            );
            let ordinary_loaded = app
                .playing
                .borrow()
                .as_ref()
                .is_some_and(|active| active.episode == position && active.owns(&status));
            if !ordinary_loaded {
                tracing::debug!(
                    position,
                    "the ordinary stream has not loaded yet; leaving it be"
                );
                return;
            }
            if matches!(status.state, PlaybackState::Idle | PlaybackState::Ended) {
                tracing::debug!(position, state = ?status.state, "not switching with nothing to continue");
                return;
            }
            // Paused is a normal way to wait: switching and staying paused
            // keeps the viewer where they were, only with a better copy.
            let paused = status.state == PlaybackState::Paused;
            let at = status
                .position
                .filter(|at| !at.is_zero())
                .or(resume)
                .unwrap_or_default();
            // The wait is measured on the wall clock, not the media
            // position: a resumed episode starts ten minutes in but is still
            // only a few seconds old, and that is exactly a good moment to
            // move to the better copy.
            if started_at.elapsed() >= Duration::from_secs(60) {
                tracing::debug!(
                    position,
                    waited = started_at.elapsed().as_secs(),
                    "too late to switch"
                );
                return;
            }

            let (web, height) = {
                let playing = app.playing.borrow();
                let Some(active) = playing.as_ref() else {
                    tracing::debug!(position, "nothing is playing to switch from");
                    return;
                };
                if active.torrent.is_some() {
                    tracing::debug!(position, "already playing from TorrServer");
                    return;
                }
                let Some(best) = active.stream.best() else {
                    tracing::debug!(position, "the ordinary stream has no rendition");
                    return;
                };
                (
                    WebStream {
                        stream: active.stream.clone(),
                        source: active.source.clone(),
                    },
                    best.height,
                )
            };
            let torrent_height = playback.stream.best().map_or(0, |variant| variant.height);
            if torrent_height < height {
                tracing::debug!(
                    position,
                    torrent_height,
                    web_height = height,
                    "the torrent is not better than the ordinary stream"
                );
                return;
            }

            let url = playback
                .stream
                .variants
                .first()
                .map(|variant| variant.url.clone())
                .unwrap_or_default();
            let active = ActiveStream {
                stream: playback.stream,
                source: "TorrServer".to_owned(),
                torrent: Some(TorrentTracks {
                    quality: playback.quality,
                    tracks: Arc::new(playback.tracks),
                }),
                opened: String::new(),
                file_loads_before: 0,
                episode: position,
            };
            if let Err(error) = start(&window, &app, active, Some(at)) {
                tracing::debug!(%error, "could not switch to the TorrServer stream");
                // The failed open may have replaced the web stream; put it
                // back rather than leaving a black picture.
                let _ = start_web(&window, &app, Ok(web), Some(at));
                return;
            }
            *app.torrent_start.borrow_mut() = Some(TorrentStart {
                url,
                fallback: Some(web),
                resume: Some(at),
                history: None,
                file_loads: status.file_loads,
                load_failures: status.load_failures,
                opened_at: Instant::now(),
                applying_tracks: false,
                pause_after_load: paused,
            });
            tracing::info!(
                position = at.as_secs(),
                height = torrent_height,
                paused,
                "switched to the TorrServer stream"
            );
        },
    );
}

/// Warms the torrent for the next episode while this one plays. The delay
/// leaves the current probe and track selection alone; by the time the viewer
/// reaches the next episode, its torrent is already cached.
fn prefetch_next(app: &App, position: i32) {
    let (service, request) = {
        let state = app.release.borrow();
        let Some(next) = state
            .episodes
            .iter()
            .map(|episode| episode.position)
            .filter(|&next| next > position)
            .min()
        else {
            return;
        };
        let Some(request) = app.torrent_request(&state, next) else {
            return;
        };
        request
    };
    tasks::background(async move {
        tokio::time::sleep(Duration::from_secs(10)).await;
        service.warm(request);
    });
}

/// Everywhere one episode might be found, in the order worth trying.
///
/// Fallback stays inside the chosen voice-over: dropping to another one would
/// silently change the language being spoken, which is not a decision a failed
/// request gets to make.
struct Attempt {
    release_id: i64,
    dubber_id: i64,
    position: i32,
    selected_source_id: Option<i64>,
    selected_source_name: String,
    /// The URL the selected source already gave us, so the common case costs
    /// no extra request.
    known: Option<String>,
    /// The voice-over's other sources, tried only if that URL fails.
    fallbacks: Vec<(i64, String)>,
}

struct WebStream {
    stream: ResolvedStream,
    source: String,
}

impl Attempt {
    fn for_episode(state: &ReleaseState, position: i32) -> Option<Self> {
        let dubber = state.selected_dubber()?;
        let selected = state.selected_source();

        Some(Self {
            release_id: state.release_id,
            dubber_id: dubber.id,
            position,
            selected_source_id: selected.map(|source| source.id).filter(|&id| id > 0),
            selected_source_name: selected
                .map(|source| source.name.clone())
                .unwrap_or_default(),
            known: state.episode_at(position).map(|e| e.url.clone()),
            fallbacks: state
                .sources
                .iter()
                .filter(|source| Some(source.id) != selected.map(|source| source.id))
                .map(|source| (source.id, source.name.clone()))
                .collect(),
        })
    }

    async fn resolve_playback(
        self,
        client: &Client,
        registry: &Registry,
        http: &reqwest::Client,
        torrent: Option<TorrentRequest>,
    ) -> (Result<WebStream>, Option<torrents::Playback>) {
        let web = self.resolve(client, registry);
        let Some((service, request)) = torrent else {
            return (web.await, None);
        };
        // The torrent is the preferred source, not a race with the ordinary
        // one. Wait for the search, metadata and track probe; Kodik only
        // starts if that produced nothing, or if it is still not ready after
        // this long — which is itself the "too slow" signal.
        const TORRENT_WAIT: Duration = Duration::from_secs(25);
        let prepare = async {
            let Some(prepared) = service.prepare(request).await else {
                return Ok(None);
            };
            torrents::Playback::from_prepared(http, prepared)
                .await
                .map(Some)
        };
        let (web, torrent) = tokio::join!(web, tokio::time::timeout(TORRENT_WAIT, prepare));
        let torrent = match torrent {
            Ok(Ok(torrent)) => torrent,
            Ok(Err(error)) => {
                tracing::debug!(%error, "could not prepare torrent playback");
                None
            }
            Err(_) => {
                tracing::debug!("torrent was not ready within the playback wait");
                None
            }
        };
        let ordinary = web.as_ref().ok().map(|web| &web.stream);
        let height = ordinary
            .and_then(ResolvedStream::best)
            .map_or(0, |variant| variant.height);
        let torrent = torrent.and_then(|mut torrent| {
            if torrent.stream.best()?.height < height {
                return None;
            }
            torrent.stream.opening = torrent
                .stream
                .opening
                .or_else(|| ordinary.and_then(|stream| stream.opening));
            Some(torrent)
        });
        (web, torrent)
    }

    /// Resolves the first source that yields a playable stream.
    async fn resolve(self, client: &Client, registry: &Registry) -> Result<WebStream> {
        let mut failures = Vec::new();

        if let Some(url) = self.known
            && let Some(stream) = try_url(registry, url, &mut failures).await
        {
            return Ok(WebStream {
                stream,
                source: self.selected_source_name,
            });
        }

        for (source_id, source) in self.fallbacks {
            let episodes = match client
                .episodes(
                    self.release_id,
                    self.dubber_id,
                    source_id,
                    EpisodeSort::Ascending,
                )
                .await
            {
                Ok(episodes) => episodes,
                Err(error) => {
                    failures.push(format!("source {source_id}: {error}"));
                    continue;
                }
            };

            let Some(episode) = episodes.into_iter().find(|e| e.position == self.position) else {
                continue;
            };

            if let Some(stream) = try_url(registry, episode.url, &mut failures).await {
                return Ok(WebStream { stream, source });
            }
        }

        bail!(
            "no source could play episode {}:\n  {}",
            self.position,
            failures.join("\n  ")
        )
    }
}

/// Resolves one URL, recording why it failed rather than propagating it.
async fn try_url(
    registry: &Registry,
    url: String,
    failures: &mut Vec<String>,
) -> Option<ResolvedStream> {
    let host = anirust_extract::host_of(&url).unwrap_or_default();
    match resolve_url(registry, url).await {
        Ok(stream) if stream.best().is_some() => Some(stream),
        Ok(_) => {
            failures.push(format!("{host}: nothing playable"));
            None
        }
        Err(_) => {
            tracing::warn!(%host, "source failed, trying the next");
            failures.push(format!("{host}: source unavailable"));
            None
        }
    }
}

fn start_web(
    window: &MainWindow,
    app: &App,
    web: Result<WebStream>,
    resume: Option<Duration>,
) -> bool {
    let result = web.and_then(|web| {
        start(
            window,
            app,
            ActiveStream {
                stream: web.stream,
                source: if web.source.trim().is_empty() {
                    "Anixart".to_owned()
                } else {
                    web.source
                },
                torrent: None,
                opened: String::new(),
                file_loads_before: 0,
                episode: 0,
            },
            resume,
        )
    });
    if let Err(error) = result {
        tracing::error!(%error, position = window.get_current_episode(), "could not play the episode");
        window.set_state("idle".into());
        window.set_playing(false);
        window.set_current_episode(0);
        window.set_episode_failed(true);
        return false;
    }
    true
}

/// Points the player at a resolved stream.
fn start(
    window: &MainWindow,
    app: &App,
    mut active: ActiveStream,
    resume: Option<Duration>,
) -> Result<()> {
    let stream = &active.stream;
    let best = stream
        .best()
        .context("resolved a stream with no renditions")?;
    tracing::info!(host = ?anirust_extract::host_of(&best.url), height = best.height, "resolved");

    let is_torrent = active.torrent.is_some();
    let (url, headers) = if is_torrent {
        // The relay's header map belongs to ordinary CDN streams. Keep
        // TorrServer Basic auth on the direct connection to TorrServer.
        (best.url.clone(), stream.headers.clone())
    } else {
        relay::route(&best.url, stream.headers.clone())
    };
    let mut source = MediaSource::new(url).headers(headers);
    source.manual_tracks = is_torrent;
    if let Some(at) = resume {
        source = source.start_at(at);
    }
    active.opened = source.url.clone();
    active.file_loads_before = app.bridge.player().status().file_loads;
    active.episode = window.get_current_episode();
    app.bridge.play(source)?;

    window.set_qualities(slint::ModelRc::new(slint::VecModel::from(
        stream
            .variants
            .iter()
            .map(|v| quality_name(v.height).into())
            .collect::<Vec<slint::SharedString>>(),
    )));
    window.set_quality(0);
    app.settings.quality.set(0);
    window.set_has_skip(stream.opening.is_some());
    window.set_source_label(active.label(best.height).into());

    *app.playing.borrow_mut() = Some(active);
    // A different file: whatever the menus list now belongs to the last one.
    app.settings.tracks_stale.set(true);
    // And any drift answered on the last file says nothing about this one.
    app.settings.reset_sync();
    // A new episode starts playing, whatever the last one was doing.
    app.settings.pause_wanted.set(None);
    Ok(())
}

impl ActiveStream {
    fn label(&self, height: u32) -> String {
        let quality = match &self.torrent {
            Some(torrent) => torrent.quality.clone(),
            None if height > 0 => format!("{height}p"),
            None => String::new(),
        };
        match (self.source.is_empty(), quality.is_empty()) {
            (true, _) => quality,
            (false, true) => self.source.clone(),
            (false, false) => format!("{} · {quality}", self.source),
        }
    }

    /// The current rendition starting at `position`, for resuming this same
    /// stream after a video processing error.
    fn source_at(&self, quality: usize, position: Duration) -> Option<MediaSource> {
        let variant = self
            .stream
            .variants
            .get(quality)
            .or_else(|| self.stream.best())?;
        let (url, headers) = if self.torrent.is_some() {
            (variant.url.clone(), self.stream.headers.clone())
        } else {
            relay::route(&variant.url, self.stream.headers.clone())
        };
        let mut source = MediaSource::new(url).headers(headers);
        source.manual_tracks = self.torrent.is_some();
        if position > Duration::ZERO {
            source = source.start_at(position);
        }
        Some(source)
    }
}

/// The file-loaded event and path keep a late snapshot of the last episode
/// from applying this episode's track selection to it.
fn poll_torrent_start(window: &MainWindow, app: &Rc<App>, status: &anirust_player::Status) -> bool {
    let mut pending = app.torrent_start.borrow_mut();
    let Some(start) = pending.as_mut() else {
        return false;
    };
    if start.applying_tracks {
        return false;
    }
    let loaded = status.loaded
        && status.file_loads != start.file_loads
        && status.path.as_deref() == Some(&start.url);
    if !loaded {
        // Opening the torrent aborts the ordinary stream that was playing.
        // libmpv reports that end-file as an error, so the first few seconds
        // are not evidence about the new file. With the neural filters on,
        // the old file's VapourSynth teardown can take several seconds, so
        // the grace is generous. Without it a late switch would see the old
        // stream's abort and fall straight back to what it was replacing.
        let settled = start.opened_at.elapsed() >= Duration::from_secs(10);
        if settled && status.load_failures != start.load_failures {
            tracing::warn!(
                host = ?anirust_extract::host_of(&start.url),
                failures = status.load_failures,
                "TorrServer file load failed; falling back"
            );
            drop(pending);
            fallback_from_torrent(window, app, anyhow::anyhow!("TorrServer file did not load"));
            return true;
        }
        if start.opened_at.elapsed() >= Duration::from_secs(25) {
            tracing::warn!(
                host = ?anirust_extract::host_of(&start.url),
                "TorrServer file did not load in time; falling back"
            );
            drop(pending);
            fallback_from_torrent(window, app, anyhow::anyhow!("TorrServer file did not load"));
            return true;
        }
        return false;
    }
    // The file-loaded event can arrive a poll before mpv has published its
    // track list. Applying a title-based selection to an empty list would
    // look like a mismatch and throw away a perfectly good torrent.
    if status.track_count < 2 {
        return false;
    }
    let tracks = app
        .playing
        .borrow()
        .as_ref()
        .and_then(|active| active.torrent.as_ref())
        .map(|torrent| Arc::clone(&torrent.tracks));
    let Some(tracks) = tracks else { return false };
    start.applying_tracks = true;
    let url = start.url.clone();
    let (done, ready) = tokio::sync::oneshot::channel();
    app.bridge
        .player()
        .later("select torrent tracks", move |player| {
            let result = if player.mpv().get_property::<String>("path").ok().as_deref()
                == Some(url.as_str())
            {
                tracks.apply(player)
            } else {
                Err(anyhow::anyhow!(
                    "the current file changed before track selection"
                ))
            };
            let _ = done.send(result);
            Ok(())
        });

    let app = Rc::clone(app);
    let weak = window.as_weak();
    let generation = app.play_generation.get();
    let _ = slint::spawn_local(async move {
        let result = ready
            .await
            .context("the player stopped before selecting tracks")
            .and_then(|result| result);
        let Some(window) = weak.upgrade() else { return };
        if app.play_generation.get() != generation {
            return;
        }
        match result {
            Ok(()) => {
                if let Some(start) = app.torrent_start.borrow_mut().take() {
                    if start.pause_after_load {
                        window.set_paused(true);
                        app.bridge
                            .player()
                            .later("pause after the torrent switch", |player| {
                                player.set_paused(true)
                            });
                    }
                    if let Some(history) = start.history {
                        history.record(&app.client);
                    }
                }
                app.settings.tracks_stale.set(true);
            }
            Err(error) => {
                tracing::warn!(%error, "TorrServer track selection failed; falling back");
                fallback_from_torrent(&window, &app, error);
            }
        }
    });
    false
}

fn fallback_from_torrent(window: &MainWindow, app: &App, error: anyhow::Error) {
    let Some(start) = app.torrent_start.borrow_mut().take() else {
        return;
    };
    tracing::warn!(%error, "could not play TorrServer stream; trying ordinary playback");
    app.bridge.stop();
    app.playing.borrow_mut().take();
    window.set_has_video(false);
    window.set_has_skip(false);
    window.set_state("loading".into());
    window.set_source_label("".into());
    if start_web(window, app, start.fallback.ok_or(error), start.resume)
        && let Some(history) = start.history
    {
        history.record(&app.client);
    }
}

/// Turns one episode URL into a stream, through an extractor when a host
/// claims it.
///
/// Routing is by host rather than by the API's `iframe` flag, which lies for
/// several of them.
async fn resolve_url(registry: &Registry, url: String) -> Result<ResolvedStream> {
    if registry.supports(&url) {
        return Ok(registry.resolve(&url).await?);
    }

    let url = anirust_extract::media_url(&url)?;
    Ok(ResolvedStream {
        variants: vec![anirust_extract::StreamVariant {
            height: anirust_extract::UNKNOWN_HEIGHT,
            kind: anirust_extract::StreamKind::classify(None, &url),
            url,
        }],
        ..Default::default()
    })
}

impl HistoryEntry {
    /// Recorded once on playback start, with the originally selected source
    /// id even when the episode came from TorrServer or another Anixart host.
    fn record(self, client: &Client) {
        let Self {
            release_id,
            source_id,
            position,
        } = self;
        let (Some(source_id), true) = (source_id, client.is_authenticated()) else {
            return;
        };

        let api = client.clone();
        tasks::spawn(
            async move { api.history_add(release_id, source_id, position).await },
            move |result| {
                if let Err(error) = result {
                    tracing::warn!(%error, position, "could not add to history");
                }
            },
        );
    }
}

/// Tells the transport whether there is an episode either side of this one.
fn show_neighbours(window: &MainWindow, state: &Rc<RefCell<ReleaseState>>, position: i32) {
    let state = state.borrow();
    window.set_has_previous(state.previous_before(position).is_some());
    window.set_has_next(state.next_after(position).is_some());
}

// ---------------------------------------------------------------------------
// Player screen
// ---------------------------------------------------------------------------

/// What the overlay's controls are set to.
///
/// Kept beside the player because "which preset is selected" is a choice the
/// interface owns; mpv has no notion of a preset once a shader list is applied.
struct Settings {
    speed: Cell<f64>,
    upscale_mode: Cell<usize>,
    upscale_quality: Cell<usize>,
    interpolation: Cell<bool>,
    force_4k: Cell<bool>,
    /// The episode loops instead of going on to the next. Not kept: it is a
    /// choice about this episode.
    repeat: Cell<bool>,
    /// Shifts in seconds. Not kept either: they belong to a source, and the
    /// next run may well play another.
    audio_delay: Cell<f64>,
    subtitle_delay: Cell<f64>,
    normalize: Cell<bool>,
    subtitle_scale: Cell<usize>,
    ass_override: Cell<bool>,
    picture: Cell<usize>,
    /// Frame generation as the menu has it: 0 off, then the target rates.
    frame_rate: Cell<usize>,
    rife_model: Cell<usize>,
    /// The tallest source RIFE runs at. The adaptive watch lowers it before
    /// it turns generation off, so a 1080p source can settle at 720p.
    rife_height: Cell<u32>,
    /// What the card can carry, from its name ([`gpus::tier`]).
    tier: gpus::Tier,
    /// Where the Vulkan RIFE is, looked for once.
    rife: Option<RifeInstall>,
    /// Which engine runs the networks: 0 Vulkan, then vs-mlrt on each of
    /// [`Backend::ALL`] — TensorRT, OpenVINO, MIGraphX.
    engine: Cell<usize>,
    /// Real-ESRGAN doubling the picture first. vs-mlrt only.
    neural_upscale: Cell<bool>,
    /// Which network doubles the picture: 0 Real-ESRGAN, 1 AnimeJaNai, 2
    /// automatic — a position in [`UpscaleNetwork::ALL`].
    upscale_network: Cell<usize>,
    /// The measured choice for automatic: 0 not measured, 1 Real-ESRGAN,
    /// 2 AnimeJaNai.
    auto_network: Cell<usize>,
    /// The engine that measurement belongs to.
    auto_engine: Cell<usize>,
    /// Whether the measuring child has been started this session.
    auto_started: Cell<bool>,
    /// Which vs-mlrt backends the menu offers: those whose plugin the
    /// program carries, for a GPU the machine has ([`offered_engines`]).
    offered: [bool; 3],
    /// vs-mlrt on each backend whose vendor runtime is there too.
    mlrt: RefCell<[Option<Mlrt>; 3]>,
    /// Only one vendor runtime can be downloaded at a time.
    runtime_fetching: Cell<bool>,
    /// Which backend that fetch is for, while one is.
    runtime_fetch_backend: Cell<Option<Backend>>,
    /// The version that fetch is installing, as the vendor names it.
    runtime_fetch_version: RefCell<String>,
    /// The fetch is an update the viewer asked for rather than the first
    /// setup, which already has a dialog of its own.
    runtime_fetch_is_update: Cell<bool>,
    /// How much of the download has arrived: 0..1, or -1 when the vendor
    /// did not say how large it is.
    runtime_progress: Cell<f32>,
    /// The download is in and the archive is being unpacked.
    runtime_unpacking: Cell<bool>,
    /// A runtime this session updated, with the version now on disk. It
    /// needs a restart, so the card says so until one happens.
    runtime_restart: RefCell<Option<(Backend, String)>>,
    /// That card was put away; the settings keep the action.
    runtime_restart_hidden: Cell<bool>,
    /// The last update failed; the card says why until retried or closed.
    runtime_update_failed: Cell<bool>,
    /// The next fetch takes the newest release the plugin can load, not the
    /// pinned one.
    fetch_latest: Cell<bool>,
    /// A newer vendor runtime is offered, never installed unasked.
    runtime_offer: Cell<bool>,
    runtime_checks: RefCell<[runtimes::VersionCheck; 3]>,
    /// When the neural filters were last switched on, until they have been
    /// seen working or failing.
    filters_since: Cell<Option<std::time::Instant>>,
    /// Whether the current enhancement has been confirmed to produce the
    /// frame rate or size asked for; once it has, a later drop back to the
    /// source's figures means the filter failed mid-episode.
    filters_working: Cell<bool>,
    /// Consecutive status ticks where confirmed working filters stopped
    /// delivering.
    filter_missing: Cell<u8>,
    /// Whether the line about TensorRT building an engine has been shown
    /// since the filters were last applied.
    engine_build_said: Cell<bool>,
    /// Only a position from the same loaded file may be used for recovery.
    recovery: Cell<Option<RecoveryPoint>>,
    /// The monitor's refresh rate as last told to mpv.
    display_fps: Cell<Option<f64>>,
    /// Whether to lower the load when frames drop, and the watch doing it.
    adaptive: Cell<bool>,
    watch: RefCell<adapt::Watch>,
    quality: Cell<usize>,
    decoder: Cell<usize>,
    /// mpv track ids behind the subtitle and audio menus.
    ///
    /// The menus are lists of labels, but mpv selects by id, and ids are
    /// neither contiguous nor equal to a position in the list. `None` in the
    /// subtitle list is the "off" entry.
    subtitles: RefCell<Vec<Option<i64>>>,
    audio: RefCell<Vec<Option<i64>>>,
    /// The subtitle track to restore when captions are switched back on.
    last_subtitle: Cell<Option<i64>>,
    /// Set when a different file is loaded.
    ///
    /// The menus are otherwise rebuilt only when the stream count changes, and
    /// two consecutive episodes routinely have the same count with different
    /// languages in it.
    tracks_stale: Cell<bool>,
    /// Failure count when the saved file was sent to mpv.
    local_load_failures: Cell<u64>,
    /// The A/V drift being answered by `audio-delay` — see [`SyncFix`].
    sync: RefCell<SyncFix>,
    /// A seek paused playback, which has to start again once the picture for
    /// the new place is actually there — see [`begin_seek`].
    seek_resume: Cell<bool>,
    /// Where that seek is going, and when it was asked for.
    seek_target: Cell<Option<Duration>>,
    /// The frame counter when the seek was asked for.
    seek_frame_mark: Cell<Option<u64>>,
    seek_since: Cell<Option<std::time::Instant>>,
    /// The pause state the viewer asked for, the state the player was in when
    /// they asked, and when. mpv's core stands still while the neural filters
    /// load, so its answer arrives seconds late; until it does, the button
    /// shows what was asked rather than what it was showing before.
    pause_wanted: Cell<Option<(bool, PlaybackState, std::time::Instant)>>,
}

/// The drift between sound and picture this player has answered by itself.
///
/// Kept apart from the delay the viewer set by hand: that one is theirs and is
/// remembered, this one is a measurement and lasts as long as the episode.
#[derive(Debug, Default)]
struct SyncFix {
    /// What has been added to `audio-delay` to answer the drift.
    applied: f64,
    /// The step applied last, and how large the drift was when it was.
    step: f64,
    before: f64,
    /// Since when an uncorrected drift has been seen.
    seen: Option<std::time::Instant>,
    /// Set when a correction made the drift larger: the measurement cannot be
    /// trusted after that, so no further one is attempted.
    refused: bool,
}

impl Settings {
    /// The player as the preferences open it.
    fn from_preferences(kept: preferences::PlayerPreferences) -> Self {
        let offered = offered_engines(Backend::ALL.map(Mlrt::ships), gpus::vendors());
        let tier = gpus::tier();
        let engine = engine_kept(kept.engine, &offered);
        let auto_network = bench::cached_auto_network(engine).unwrap_or(0);
        let rife_height = if kept.rife_height > 0 {
            kept.rife_height
                .min(if tier == gpus::Tier::Small { 720 } else { 1080 })
        } else if tier == gpus::Tier::Small {
            720
        } else {
            1080
        };
        Self {
            speed: Cell::new(kept.speed),
            upscale_mode: Cell::new(kept.upscale_mode.min(UpscaleMode::ALL.len() - 1)),
            upscale_quality: Cell::new(kept.upscale_quality.min(UpscaleQuality::ALL.len() - 1)),
            interpolation: Cell::new(kept.interpolation && kept.frame_rate == 0),
            force_4k: Cell::new(kept.force_4k),
            repeat: Cell::new(false),
            audio_delay: Cell::new(0.0),
            subtitle_delay: Cell::new(0.0),
            normalize: Cell::new(kept.normalize),
            subtitle_scale: Cell::new(kept.subtitle_scale.min(SUBTITLE_SCALES.len() - 1)),
            ass_override: Cell::new(kept.ass_override),
            picture: Cell::new(kept.picture.min(PictureAdjust::PRESETS.len() - 1)),
            frame_rate: Cell::new(kept.frame_rate.min(adapt::RATE_HALF_DISPLAY)),
            rife_model: Cell::new(kept.rife_model.min(RifeModel::ALL.len() - 1)),
            rife_height: Cell::new(rife_height),
            tier,
            rife: RifeInstall::find(),
            engine: Cell::new(engine),
            neural_upscale: Cell::new(kept.neural_upscale),
            upscale_network: Cell::new(kept.upscale_network.min(UpscaleNetwork::ALL.len() - 1)),
            auto_network: Cell::new(auto_network),
            auto_engine: Cell::new(engine),
            auto_started: Cell::new(false),
            offered,
            mlrt: RefCell::new(Backend::ALL.map(Mlrt::find)),
            runtime_fetching: Cell::new(false),
            runtime_fetch_backend: Cell::new(None),
            runtime_fetch_version: RefCell::new(String::new()),
            runtime_fetch_is_update: Cell::new(false),
            runtime_progress: Cell::new(-1.0),
            runtime_unpacking: Cell::new(false),
            runtime_restart: RefCell::new(None),
            runtime_restart_hidden: Cell::new(false),
            runtime_update_failed: Cell::new(false),
            fetch_latest: Cell::new(false),
            runtime_offer: Cell::new(false),
            runtime_checks: RefCell::new(Default::default()),
            filters_since: Cell::new(None),
            filters_working: Cell::new(false),
            filter_missing: Cell::new(0),
            engine_build_said: Cell::new(false),
            recovery: Cell::new(None),
            display_fps: Cell::new(None),
            adaptive: Cell::new(kept.adaptive),
            watch: RefCell::new(adapt::Watch::default()),
            quality: Cell::new(0),
            decoder: Cell::new(kept.decoder.min(DECODERS.len() - 1)),
            subtitles: RefCell::new(Vec::new()),
            audio: RefCell::new(Vec::new()),
            last_subtitle: Cell::new(None),
            tracks_stale: Cell::new(true),
            local_load_failures: Cell::new(0),
            sync: RefCell::new(SyncFix::default()),
            seek_resume: Cell::new(false),
            seek_target: Cell::new(None),
            seek_frame_mark: Cell::new(None),
            seek_since: Cell::new(None),
            pause_wanted: Cell::new(None),
        }
    }
}

impl Settings {
    /// The load the menus put on the GPU.
    fn load(&self) -> adapt::Load {
        adapt::Load {
            upscale_mode: self.upscale_mode.get(),
            upscale_quality: self.upscale_quality.get(),
            frame_rate: self.frame_rate.get(),
            rife_model: self.rife_model.get(),
            rife_height: self
                .enhancement()
                .frames
                .map_or(720, |generation| generation.max_height),
            neural_upscale: self.on_mlrt() && self.neural_upscale.get(),
            display_hz: self.display_fps.get().map_or(0, |fps| fps.round() as u32),
        }
    }

    fn set_load(&self, load: adapt::Load) {
        self.upscale_mode.set(load.upscale_mode);
        self.upscale_quality.set(load.upscale_quality);
        self.frame_rate.set(load.frame_rate);
        self.rife_model.set(load.rife_model);
        self.rife_height.set(load.rife_height);
        if !load.neural_upscale {
            self.neural_upscale.set(false);
        }
    }

    /// Forgets the A/V correction, so the next measurement starts again from
    /// the delay the viewer set.
    fn reset_sync(&self) {
        *self.sync.borrow_mut() = SyncFix::default();
    }

    /// The frame generation the menus are set to, if any and if possible.
    /// The rate the frame-generation menu asks for, if any.
    fn target_rate(&self) -> Option<TargetRate> {
        match self.frame_rate.get() {
            adapt::RATE_DOUBLE => Some(TargetRate::Double),
            adapt::RATE_SIXTY => Some(TargetRate::Sixty),
            adapt::RATE_120 => Some(TargetRate::HundredTwenty),
            adapt::RATE_DISPLAY => Some(TargetRate::Display),
            adapt::RATE_HALF_DISPLAY => Some(TargetRate::HalfDisplay),
            _ => None,
        }
    }

    /// The vs-mlrt backend chosen, if one is.
    fn backend(&self) -> Option<Backend> {
        Backend::ALL.get(self.engine.get().checked_sub(1)?).copied()
    }

    /// Whether a vs-mlrt backend is chosen and complete.
    fn on_mlrt(&self) -> bool {
        self.backend()
            .is_some_and(|backend| self.mlrt.borrow()[backend_index(backend)].is_some())
    }

    /// Whether TensorRT in particular is chosen and complete: it alone keeps
    /// 1080p at its size, and builds engines the first time.
    fn on_tensorrt(&self) -> bool {
        self.on_mlrt() && self.backend() == Some(Backend::TensorRt)
    }

    /// Looks for the vendor runtimes again, after one was fetched.
    fn refresh_mlrt(&self) {
        *self.mlrt.borrow_mut() = Backend::ALL.map(Mlrt::find);
    }

    fn show_engine(&self, window: &MainWindow) {
        window.set_neural_engine(self.engine.get() as i32);
        let ready = self.on_mlrt();
        window.set_engine_ready(ready);
        window.set_neural_upscale(ready && self.neural_upscale.get());
        let download = self.backend().and_then(Backend::runtime_download);
        window.set_runtime_version(
            self.backend()
                .and_then(runtimes::installed_version)
                .unwrap_or_default()
                .into(),
        );
        window.set_runtime_name(self.backend().map_or("", backend_name).into());
        window.set_runtime_offer(self.runtime_offer.get());
        window.set_engine_fetchable(
            download.is_some()
                && self
                    .backend()
                    .and_then(Backend::managed_runtime_dir)
                    .is_some(),
        );
        self.show_runtime_check(window);
    }

    fn show_runtime_check(&self, window: &MainWindow) {
        use runtimes::VersionCheck;
        let (state, version, installed, newer, mismatch, installable) = {
            let checks = self.runtime_checks.borrow();
            let check = self
                .backend()
                .map(|backend| &checks[backend_index(backend)]);
            match check {
                Some(VersionCheck::Checking) => {
                    ("checking", String::new(), None, false, false, false)
                }
                Some(VersionCheck::Failed) => ("failed", String::new(), None, false, false, false),
                Some(VersionCheck::Latest {
                    version,
                    installed,
                    newer,
                    mismatch,
                    installable,
                }) => (
                    "latest",
                    version.clone(),
                    installed.clone(),
                    *newer,
                    *mismatch,
                    *installable,
                ),
                _ => ("", String::new(), None, false, false, false),
            }
        };
        window.set_runtime_check_state(state.into());
        window.set_runtime_latest(version.as_str().into());
        window.set_runtime_newer(newer);
        window.set_runtime_mismatch(mismatch);
        window.set_runtime_update_available(installable && (newer || mismatch));
        if let Some(installed) = installed {
            window.set_runtime_version(installed.into());
        }
        self.show_runtime_card(window);
    }

    /// The card in the window's corner: an offer, a download under way, or
    /// the restart an update needs. The settings row mirrors it for the
    /// engine on screen.
    fn show_runtime_card(&self, window: &MainWindow) {
        let mut state = "";
        let mut name = String::new();
        let mut version = String::new();
        let mut progress = -1.0;
        let mut updating = false;
        let mut restart = false;

        if self.runtime_fetching.get() && self.runtime_fetch_is_update.get() {
            let fetching = self.runtime_fetch_backend.get();
            state = if self.runtime_unpacking.get() {
                "installing"
            } else {
                "downloading"
            };
            name = fetching.map_or("", backend_name).to_owned();
            version = self.runtime_fetch_version.borrow().clone();
            progress = if self.runtime_unpacking.get() {
                1.0
            } else {
                self.runtime_progress.get()
            };
            updating = fetching == self.backend();
        } else if let Some((backend, updated)) = self.runtime_restart.borrow().clone() {
            restart = Some(backend) == self.backend();
            if restart {
                // The check that found the update still holds the old version;
                // the restart line and the settings row must name the one now
                // on disk.
                window.set_runtime_version(updated.clone().into());
            }
            if !self.runtime_restart_hidden.get() {
                state = "restart";
                name = backend_name(backend).to_owned();
                version = updated;
                progress = 0.0;
            }
        } else if let Some(backend) = self.backend()
            && let Some((latest, mismatch)) = self.offered_runtime(backend)
            && self.runtime_offer.get()
        {
            if self.runtime_update_failed.get() {
                state = "failed";
            } else if mismatch {
                state = "mismatch";
            } else {
                state = "offer";
            }
            name = backend_name(backend).to_owned();
            version = latest;
            progress = 0.0;
        }

        window.set_runtime_card_state(state.into());
        window.set_runtime_card_name(name.into());
        window.set_runtime_card_version(version.into());
        window.set_runtime_update_progress(progress);
        window.set_runtime_updating(updating);
        window.set_runtime_restart(restart);
    }

    /// A version the shipped plugin can use and this copy can install, with
    /// whether the installed one is the wrong side of it.
    fn offered_runtime(&self, backend: Backend) -> Option<(String, bool)> {
        match &self.runtime_checks.borrow()[backend_index(backend)] {
            runtimes::VersionCheck::Latest {
                version,
                newer,
                mismatch,
                installable: true,
                ..
            } if *newer || *mismatch => Some((version.clone(), *mismatch)),
            _ => None,
        }
    }

    /// What the menus ask the neural filters for.
    ///
    /// TensorRT keeps 1080p sources at their size up to about 72 frames a
    /// second — it makes 66 at 1080p — and brings them down to 720p above
    /// that; Vulkan always brings them down.
    fn enhancement(&self) -> Enhancement {
        let tensorrt = self.on_tensorrt();
        let frames = self.target_rate().map(|rate| {
            let target = match rate {
                TargetRate::Double => 60.0,
                TargetRate::Sixty => 60.0,
                TargetRate::HundredTwenty => 120.0,
                TargetRate::Display => self.display_fps.get().unwrap_or(60.0),
                TargetRate::HalfDisplay => self.display_fps.get().unwrap_or(120.0) / 2.0,
            };
            FrameGeneration {
                rate,
                model: RifeModel::ALL[self.rife_model.get()],
                max_height: {
                    let ceiling = if tensorrt && self.tier >= gpus::Tier::Medium && target <= 72.0 {
                        1080
                    } else {
                        720
                    };
                    self.rife_height.get().min(ceiling)
                },
            }
        });
        Enhancement {
            frames,
            upscale: self.on_mlrt() && self.neural_upscale.get(),
            upscale_max_height: self.upscale_limit(),
            network: match UpscaleNetwork::at(self.upscale_network.get()) {
                // Until the one-time measurement lands, the light network is
                // the safe choice; if it is not installed the script falls
                // back to Real-ESRGAN anyway.
                UpscaleNetwork::Auto => match self.auto_network.get() {
                    1 => UpscaleNetwork::Esrgan,
                    _ => UpscaleNetwork::Anime,
                },
                chosen => chosen,
            },
        }
    }

    /// Whether the picture goes through the neural filters.
    ///
    /// mpv tears a VapourSynth script down and evaluates it again on every
    /// seek; with TensorRT that is seconds before a frame comes back.
    fn neural_picture(&self) -> bool {
        !self.enhancement().is_empty()
    }

    /// The tallest source the hierarchy of card and network allows.
    ///
    /// 1080p doubled is 4K, which only the large cards carry in time; the
    /// rest stop at 720p, where doubling reaches 1440p. Until the light
    /// network is fetched, Real-ESRGAN sets a 720p ceiling of its own.
    fn upscale_max_height(&self) -> u32 {
        if self.tier == gpus::Tier::Large {
            1080
        } else {
            720
        }
    }

    /// [`Self::upscale_max_height`] with the network's own ceiling.
    fn upscale_limit(&self) -> u32 {
        use anirust_player::frames::light_upscale;
        let chosen = UpscaleNetwork::at(self.upscale_network.get());
        let network = if chosen != UpscaleNetwork::Esrgan
            && self.on_tensorrt()
            && light_upscale::installed().is_some()
        {
            light_upscale::MAX_HEIGHT
        } else {
            anirust_player::frames::NEURAL_UPSCALE_MAX_HEIGHT
        };
        self.upscale_max_height().min(network)
    }

    /// Applies the menus' neural filters to the player.
    ///
    /// vs-mlrt when a backend is chosen and complete; Vulkan otherwise,
    /// which also covers a backend chosen before its runtime is there.
    ///
    /// Queued rather than done here: configuring VapourSynth runs Python,
    /// the models may be copied, and mpv loads the filter on its own thread,
    /// none of which the window should wait for.
    fn apply_generation(&self, player: &Player) {
        /// What the networks borrow, owned so that it can cross threads.
        enum Owned {
            Mlrt(Mlrt),
            Vulkan(RifeInstall),
        }

        let enhancement = self.enhancement();
        let chosen = self
            .backend()
            .and_then(|backend| self.mlrt.borrow()[backend_index(backend)].clone());
        let owned = match (chosen, self.rife.as_ref()) {
            (Some(mlrt), _) => Some(Owned::Mlrt(mlrt)),
            (None, Some(rife)) => Some(Owned::Vulkan(rife.clone())),
            (None, None) => None,
        };
        let wanted = owned.filter(|_| !enhancement.is_empty());
        self.filters_since
            .set(wanted.is_some().then(std::time::Instant::now));
        self.filters_working.set(false);
        self.filter_missing.set(0);
        self.engine_build_said.set(false);
        player.later("neural filters", move |player| {
            let networks = wanted.as_ref().map(|owned| match owned {
                Owned::Mlrt(mlrt) => Networks::Mlrt(mlrt),
                Owned::Vulkan(rife) => Networks::Vulkan(rife),
            });
            if networks.is_some() {
                anirust_player::frames::prepare_vapoursynth();
            }
            player.set_enhancement(networks.map(|networks| (networks, enhancement)))
        });
    }

    /// The upscaling the menus are set to, or none under the neural upscale:
    /// the network has restored the detail and doubled the picture already,
    /// mpv's own scaler takes it the rest of the way, and Anime4K on top only
    /// spends the GPU — on 720p sources, enough to tip a 4070 Ti SUPER into
    /// dropping frames. The two are alternatives, never layers.
    fn upscale(&self) -> UpscalePreset {
        if self.on_mlrt() && self.neural_upscale.get() {
            return UpscalePreset::OFF;
        }
        UpscalePreset::new(
            UpscaleMode::ALL[self.upscale_mode.get()],
            UpscaleQuality::ALL[self.upscale_quality.get()],
        )
    }

    /// Applies both halves of the neural work together.
    ///
    /// They decide each other: turning the network on must clear Anime4K's
    /// shaders, and a backend that becomes usable must do the same. Applying
    /// one without the other is what leaves both running at once.
    fn apply_effects(&self, player: &Player) {
        self.apply_generation(player);
        let preset = self.upscale();
        player.later("upscaling", move |player| player.set_upscale(preset));
    }

    /// Turns the menus' neural filters off and forgets any pending check.
    fn clear_generation(&self) {
        self.frame_rate.set(0);
        self.neural_upscale.set(false);
        self.filters_since.set(None);
        self.filters_working.set(false);
        self.filter_missing.set(0);
        self.engine_build_said.set(false);
        self.watch.borrow_mut().reset();
    }

    /// Turns the menus' neural filters off after a video processing failure.
    ///
    /// The player drops its filter and restores the decoder through
    /// [`Self::apply_effects`]; the current stream and position are left to
    /// the caller so playback can continue where it was. The preference is
    /// updated too when settings are remembered, so the next start does not
    /// ask for the same failing filter again.
    fn disable_generation(
        &self,
        window: &MainWindow,
        player: &Player,
        prefs: &Cell<preferences::Preferences>,
    ) {
        self.clear_generation();
        self.apply_effects(player);
        window.set_frame_rate(0);
        window.set_neural_upscale(false);

        let mut all = prefs.get();
        if all.player.remember {
            all.player.frame_rate = 0;
            all.player.neural_upscale = false;
            prefs.set(all);
            all.save();
        }
    }
}

/// mpv `hwdec` values behind the decoder choice, in the order the sheet lists
/// them: automatic, hardware, software.
const DECODERS: [&str; 3] = [anirust_player::DEFAULT_HWDEC, "nvdec,vaapi", "no"];

/// How fast the picture plays while the button is held down on it.
const HOLD_SPEED: f64 = 2.0;

/// Subtitle sizes the menu offers, as mpv's `sub-scale`.
const SUBTITLE_SCALES: [f64; 5] = [0.75, 1.0, 1.25, 1.5, 2.0];

/// How far one press moves a delay, in seconds.
const DELAY_STEP: f64 = 0.1;

/// Where screenshots go: a folder of the user's pictures.
fn screenshots_dir() -> Option<std::path::PathBuf> {
    dirs::picture_dir()
        .or_else(dirs::home_dir)
        .map(|dir| dir.join("AniRust"))
}

/// Where subtitles look for fonts the system lacks. Fan subtitles name fonts
/// nobody has installed; dropped here, they are found.
fn subtitle_fonts_dir() -> Option<std::path::PathBuf> {
    dirs::data_dir().map(|dir| dir.join("anirust").join("fonts"))
}

/// A line for fetching NVIDIA's runtime: how much has come, then unpacking.
/// The kept engine, if the menu still offers it; Vulkan otherwise — a choice
/// made with another build or another GPU would leave a chip selected that
/// the menu no longer shows.
fn engine_kept(kept: usize, offered: &[bool; 3]) -> usize {
    match kept {
        0 => 0,
        engine if offered.get(engine - 1).copied().unwrap_or(false) => engine,
        _ => 0,
    }
}

/// The vs-mlrt backends the menu offers: each one this build carries, where
/// the machine has a GPU of its maker. Where the GPUs cannot be told, every
/// one this build carries — better a choice that may not run than none.
fn offered_engines(shipped: [bool; 3], vendors: Option<&[u32]>) -> [bool; 3] {
    let mut offered = shipped;
    if let Some(vendors) = vendors {
        for (at, backend) in Backend::ALL.into_iter().enumerate() {
            offered[at] &= vendors.contains(&backend.gpu_vendor());
        }
    }
    offered
}

/// A backend's name, for lines on screen.
fn backend_name(backend: Backend) -> &'static str {
    match backend {
        Backend::TensorRt => "TensorRT",
        Backend::OpenVino => "OpenVINO",
        Backend::MigraphX => "MIGraphX",
    }
}

/// A stable key for "this engine, this version", to remember a refused
/// update without a string in the copyable preferences.
fn engine_update_key(backend: Backend, version: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for byte in backend_name(backend)
        .bytes()
        .chain(std::iter::once(b':'))
        .chain(version.bytes())
    {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x100_0000_01b3);
    }
    hash
}

const PREFERRED_BACKENDS: [Backend; 3] = [Backend::TensorRt, Backend::MigraphX, Backend::OpenVino];

/// The highest-priority engine this build offers for a detected GPU.
fn recommended_engine(vendors: Option<&[u32]>, offered: &[bool; 3]) -> usize {
    let vendors = vendors.unwrap_or_default();
    // Prefer TensorRT on a mixed-GPU machine, then AMD over integrated Intel.
    PREFERRED_BACKENDS
        .into_iter()
        .find(|&backend| offered[backend_index(backend)] && vendors.contains(&backend.gpu_vendor()))
        .map_or(0, |backend| backend_index(backend) + 1)
}

/// A backend's place in [`Backend::ALL`], and in the menus' engine list
/// after Vulkan.
fn backend_index(backend: Backend) -> usize {
    Backend::ALL
        .iter()
        .position(|candidate| *candidate == backend)
        .unwrap_or(0)
}

fn wire_runtime_checks(
    window: &MainWindow,
    settings: &Rc<Settings>,
    http: reqwest::Client,
    prefs: &Rc<Cell<preferences::Preferences>>,
) {
    let chosen = Rc::clone(settings);
    let weak = window.as_weak();
    let prefs = Rc::clone(prefs);
    window.on_check_runtime_version(move || {
        let Some(window) = weak.upgrade() else { return };
        let Some(backend) = chosen.backend() else {
            return;
        };
        let index = backend_index(backend);
        {
            let mut checks = chosen.runtime_checks.borrow_mut();
            if matches!(checks[index], runtimes::VersionCheck::Checking) {
                return;
            }
            checks[index] = runtimes::VersionCheck::Checking;
        }
        chosen.runtime_offer.set(false);
        chosen.runtime_update_failed.set(false);
        window.set_runtime_offer(false);
        chosen.show_runtime_check(&window);
        let chosen = Rc::clone(&chosen);
        let weak = weak.clone();
        let http = http.clone();
        let prefs = Rc::clone(&prefs);
        tasks::spawn(
            async move { runtimes::check_version(backend, &http).await },
            move |result| {
                let offer = match &result {
                    Ok(runtimes::VersionCheck::Latest {
                        version,
                        newer,
                        mismatch,
                        installable: true,
                        ..
                    }) if *newer || *mismatch => {
                        prefs.get().dismissed_engine_update != engine_update_key(backend, version)
                    }
                    _ => false,
                };
                chosen.runtime_checks.borrow_mut()[index] = result.unwrap_or_else(|error| {
                    tracing::warn!(%error, ?backend, "could not check the runtime release");
                    runtimes::VersionCheck::Failed
                });
                chosen.runtime_offer.set(offer);
                if let Some(window) = weak.upgrade() {
                    chosen.show_runtime_check(&window);
                    window.set_runtime_offer(offer);
                }
            },
        );
    });

    let chosen = Rc::clone(settings);
    let weak = window.as_weak();
    window.on_open_runtime_releases(move || {
        if let (Some(window), Some(backend)) = (weak.upgrade(), chosen.backend()) {
            window.invoke_open_link(runtimes::releases_url(backend).into());
        }
    });
}

fn describe_fetch(progress: runtimes::Progress, ru: bool) -> String {
    const MB: u64 = 1024 * 1024;
    match (progress, ru) {
        (
            runtimes::Progress::Fetching {
                done,
                total: Some(total),
            },
            true,
        ) => {
            let percent = (done * 100).checked_div(total).unwrap_or(0).min(100);
            format!("Скачано {} из {} МБ ({percent}%)", done / MB, total / MB)
        }
        (
            runtimes::Progress::Fetching {
                done,
                total: Some(total),
            },
            false,
        ) => {
            let percent = (done * 100).checked_div(total).unwrap_or(0).min(100);
            format!("{} of {} MB ({percent}%)", done / MB, total / MB)
        }
        (runtimes::Progress::Fetching { done, total: None }, true) => {
            format!("Скачано {} МБ", done / MB)
        }
        (runtimes::Progress::Fetching { done, total: None }, false) => format!("{} MB", done / MB),
        (runtimes::Progress::Unpacking, true) => "Распаковываю…".to_owned(),
        (runtimes::Progress::Unpacking, false) => "Unpacking…".to_owned(),
    }
}

/// A delay as the menu shows it: "0", "+0.3", "−1.2", with a decimal comma
/// in Russian.
fn format_delay(seconds: f64, ru: bool) -> String {
    if seconds.abs() < DELAY_STEP / 2.0 {
        return "0".to_owned();
    }
    let text = format!("{seconds:+.1}").replace('-', "−");
    if ru { text.replace('.', ",") } else { text }
}

/// A delay moved one step either way, or back to none, rounded to the step
/// so that ten presses come back to exactly where they started.
fn step_delay(current: f64, direction: i32) -> f64 {
    if direction == 0 {
        return 0.0;
    }
    ((current + f64::from(direction.signum()) * DELAY_STEP) / DELAY_STEP).round() * DELAY_STEP
}

/// The rates the speed menu offers, which are also the notches `<` and `>`
/// step between.
const SPEEDS: [f64; 7] = [0.5, 0.75, 1.0, 1.25, 1.5, 1.75, 2.0];

/// Sets the loudness from a key or the player's bar.
type SetVolume = dyn Fn(&MainWindow, i64);

/// Puts a line on screen for a moment.
///
/// The counter is not decoration: Slint hides this on a `changed` handler, so
/// pressing the same key twice has to look like a change or the second press
/// would leave the first one's timer to expire on it.
fn show_hint(window: &MainWindow, text: String) {
    use std::sync::atomic::{AtomicU32, Ordering};
    static NONCE: AtomicU32 = AtomicU32::new(0);

    let nonce = NONCE.fetch_add(1, Ordering::Relaxed);
    // A zero-width space carries the counter without printing it.
    let padding = "\u{200b}".repeat((nonce % 4) as usize + 1);
    window.set_hint(format!("{text}{padding}").into());
}

fn wire_player(window: &MainWindow, app: &Rc<App>) -> Rc<dyn Fn()> {
    let player = app.bridge.player();
    let settings = &app.settings;
    let playing = &app.playing;
    let bridge = &app.bridge;

    let preferred = recommended_engine(gpus::vendors(), &settings.offered);
    let choices = PREFERRED_BACKENDS
        .into_iter()
        .map(backend_index)
        .filter(|&index| settings.offered[index])
        .map(|index| index as i32 + 1)
        .chain(std::iter::once(0))
        .collect::<Vec<_>>();
    window.set_engine_choices(slint::ModelRc::new(slint::VecModel::from(choices)));
    window.set_recommended_engine(preferred as i32);
    window.set_migraphx_installer_available(runtimes::can_install_migraphx());
    settings.show_engine(window);
    wire_runtime_checks(window, settings, app.http.clone(), &app.prefs);
    if app.prefs.get().check_updates && settings.on_mlrt() {
        window.invoke_check_runtime_version();
    }

    // The player opens as it was left, when that is kept.
    let kept = app.prefs.get().player.in_force();
    let upscale = settings.upscale();
    let interpolation = settings.interpolation.get();
    let decoder = DECODERS[settings.decoder.get()];
    let normalize = settings.normalize.get();
    let subtitle_scale = SUBTITLE_SCALES[settings.subtitle_scale.get()];
    let ass_override = settings.ass_override.get();
    let picture = PictureAdjust::PRESETS[settings.picture.get()];
    player.later("the kept player settings", move |player| {
        player.set_speed(kept.speed)?;
        player.set_volume(kept.volume)?;
        player.set_upscale(upscale)?;
        player.set_interpolation(interpolation)?;
        player.set_hwdec(decoder)?;
        player.set_loudness_normalization(normalize)?;
        player.set_subtitle_scale(subtitle_scale)?;
        player.set_ass_override(ass_override)?;
        player.set_picture(picture)
    });
    settings.apply_generation(player);

    bridge.set_force_4k(kept.force_4k);
    window.set_force_4k(kept.force_4k);
    window.set_volume(i32::try_from(kept.volume.clamp(0, 150)).unwrap_or(100));
    window.set_muted(false);

    if let Some(fonts) = subtitle_fonts_dir() {
        let ready = std::fs::create_dir_all(&fonts)
            .map_err(anyhow::Error::from)
            .and_then(|()| Ok(player.set_subtitle_fonts_dir(Some(&fonts))?));
        if let Err(error) = ready {
            tracing::warn!(%error, dir = %fonts.display(), "the subtitle fonts folder is not in use");
        }
    }

    // Writes the player's settings out, when they are kept.
    let keep: Rc<dyn Fn()> = {
        let prefs = Rc::clone(&app.prefs);
        let settings = Rc::clone(&app.settings);
        let weak = window.as_weak();
        Rc::new(move || {
            let mut all = prefs.get();
            if !all.player.remember {
                return;
            }
            all.player.speed = settings.speed.get();
            all.player.upscale_mode = settings.upscale_mode.get();
            all.player.upscale_quality = settings.upscale_quality.get();
            all.player.interpolation = settings.interpolation.get();
            all.player.decoder = settings.decoder.get();
            // The window's level, which a queued change may not have reached
            // the player with yet.
            if let Some(window) = weak.upgrade() {
                all.player.volume = i64::from(window.get_volume());
            }
            all.player.force_4k = settings.force_4k.get();
            all.player.normalize = settings.normalize.get();
            all.player.subtitle_scale = settings.subtitle_scale.get();
            all.player.ass_override = settings.ass_override.get();
            all.player.picture = settings.picture.get();
            all.player.frame_rate = settings.frame_rate.get();
            all.player.rife_model = settings.rife_model.get();
            all.player.adaptive = settings.adaptive.get();
            all.player.engine = settings.engine.get();
            all.player.neural_upscale = settings.neural_upscale.get();
            all.player.upscale_network = settings.upscale_network.get();
            prefs.set(all);
            all.save();
        })
    };

    // Re-sends the pointer where it is, so the cursor the hidden controls
    // asked for is applied without waiting for the mouse to move.
    {
        let keep_now = Rc::clone(&keep);
        let chosen = Rc::clone(settings);
        let bridge = Rc::clone(bridge);
        let weak = window.as_weak();
        window.on_toggle_force_4k(move || {
            let Some(window) = weak.upgrade() else { return };
            let on = !chosen.force_4k.get();
            chosen.force_4k.set(on);
            bridge.set_force_4k(on);
            window.set_force_4k(on);
            keep_now();
        });
    }

    let weak = window.as_weak();
    window.on_pointer_hidden(move |x, y| {
        let Some(window) = weak.upgrade() else { return };
        window
            .window()
            .dispatch_event(slint::platform::WindowEvent::PointerMoved {
                position: slint::LogicalPosition::new(x, y),
            });
    });

    // Everything the viewer changes from here on is queued for the player's
    // own thread: mpv can stand still for seconds while the neural filters
    // load, and a click should never wait that out with the window frozen.
    let chosen = Rc::clone(settings);
    let weak = window.as_weak();
    window.on_toggle_pause(move || {
        let Some(window) = weak.upgrade() else { return };
        // A pause the viewer asked for wins over one a seek asked for: the
        // seek must not start playing again under their hand.
        chosen.seek_resume.set(false);
        chosen.seek_since.set(None);
        // From the icon on screen, not from mpv's answer: with the neural
        // filters loading, the core is stood still and mpv repeats what it
        // said before the click. The click means the other one, and the queue
        // applies it the moment the core is free.
        let wanted = !window.get_paused();
        chosen.pause_wanted.set(Some((
            wanted,
            player.status().state,
            std::time::Instant::now(),
        )));
        window.set_paused(wanted);
        player.later("pause", move |player| player.set_paused(wanted));
    });

    let chosen = Rc::clone(settings);
    let seeking = Rc::clone(bridge);
    window.on_seek_relative(move |delta| {
        let delta = f64::from(delta);
        let at = player.status().position.unwrap_or_default().as_secs_f64();
        let target = Duration::from_secs_f64((at + delta).max(0.0));
        begin_seek(player, &seeking, &chosen, Some(target));
        player.later("seek", move |player| player.seek_by(delta));
    });

    let chosen = Rc::clone(settings);
    let seeking = Rc::clone(bridge);
    window.on_seek_fraction(move |fraction| {
        let Some(duration) = player.status().duration else {
            return;
        };
        let target = duration.mul_f64(f64::from(fraction).clamp(0.0, 1.0));
        begin_seek(player, &seeking, &chosen, Some(target));
        player.later("seek", move |player| player.seek_to(target));
    });

    let current = Rc::clone(playing);
    let chosen = Rc::clone(settings);
    let seeking = Rc::clone(bridge);
    window.on_skip_opening(move |fixed| {
        let ends_at = if fixed {
            None
        } else {
            current
                .borrow()
                .as_ref()
                .and_then(|active| active.stream.opening)
                .map(|range| Duration::from_secs(u64::from(range.end)))
        };
        // Where the player will land, so the pause can end when it does. A
        // known opening already passed seeks nowhere, and must not pause.
        let position = player.status().position.unwrap_or_default();
        let target = match ends_at {
            Some(end) if end > position => Some(end),
            Some(_) => None,
            None => Some(position + Duration::from_secs(anirust_player::DEFAULT_OPENING_SECS)),
        };
        begin_seek(player, &seeking, &chosen, target);
        player.later("skip the opening", move |player| {
            player.skip_opening(ends_at)
        });
    });

    let advance = wire_stepping(window, app);

    let chosen = Rc::clone(settings);
    let keep_now = Rc::clone(&keep);
    window.on_set_speed(move |speed| {
        let speed = f64::from(speed);
        chosen.speed.set(speed);
        player.later("speed", move |player| player.set_speed(speed));
        keep_now();
    });

    let chosen = Rc::clone(settings);
    let keep_now = Rc::clone(&keep);
    window.on_set_upscale(move |index| {
        let index = (index.max(0) as usize).min(UpscaleMode::ALL.len() - 1);
        chosen.upscale_mode.set(index);
        keep_now();
        let preset = chosen.upscale();
        player.later("upscaling", move |player| player.set_upscale(preset));
    });

    let chosen = Rc::clone(settings);
    let keep_now = Rc::clone(&keep);
    window.on_set_upscale_quality(move |index| {
        let index = (index.max(0) as usize).min(UpscaleQuality::ALL.len() - 1);
        chosen.upscale_quality.set(index);
        keep_now();
        let preset = chosen.upscale();
        player.later("upscaling quality", move |player| {
            player.set_upscale(preset)
        });
    });

    let chosen = Rc::clone(settings);
    let keep_now = Rc::clone(&keep);
    let weak = window.as_weak();
    window.on_toggle_interpolation(move || {
        let next = !chosen.interpolation.get();
        // As above: one temporal effect at a time. Turning mpv's on turns
        // RIFE off, and the menu follows.
        if next && chosen.frame_rate.get() > 0 {
            chosen.frame_rate.set(0);
            chosen.apply_generation(player);
            if let Some(window) = weak.upgrade() {
                window.set_frame_rate(0);
            }
        }
        chosen.interpolation.set(next);
        keep_now();
        player.later("interpolation", move |player| {
            player.set_interpolation(next)
        });
    });

    // Switching rendition reopens a different URL, so playback resumes where
    // it left off rather than starting over.
    let chosen = Rc::clone(settings);
    let current = Rc::clone(playing);
    let switch = Rc::clone(bridge);
    let weak = window.as_weak();
    window.on_set_quality(move |index| {
        let index = index.max(0) as usize;
        let (label, opened, source, file_loads_before) = {
            let active_guard = current.borrow();
            let Some(active) = active_guard
                .as_ref()
                .filter(|active| active.torrent.is_none())
            else {
                return;
            };
            let stream = &active.stream;
            let Some(variant) = stream.variants.get(index) else {
                return;
            };
            chosen.quality.set(index);

            let status = player.status();
            let resume = status.position.unwrap_or_default();
            let mut source = {
                let (url, headers) = relay::route(&variant.url, stream.headers.clone());
                MediaSource::new(&url).headers(
                    headers
                        .iter()
                        .map(|(name, value)| (name.as_str(), value.as_str())),
                )
            };
            if resume > Duration::ZERO {
                source = source.start_at(resume);
            }
            let opened = source.url.clone();
            (
                active.label(variant.height),
                opened,
                source,
                status.file_loads,
            )
        };

        if let Err(error) = switch.play(source) {
            tracing::warn!(%error, "quality change failed");
            return;
        }
        if let Some(active) = current.borrow_mut().as_mut() {
            active.opened = opened;
            active.file_loads_before = file_loads_before;
        }
        chosen.tracks_stale.set(true);
        if let Some(window) = weak.upgrade() {
            window.set_source_label(label.into());
        }
    });

    let chosen = Rc::clone(settings);
    window.on_set_subtitle_track(move |index| {
        let Some(&id) = chosen.subtitles.borrow().get(index.max(0) as usize) else {
            return;
        };
        player.later("subtitle track", move |player| {
            player.set_subtitle_track(id)
        });
    });

    let chosen = Rc::clone(settings);
    window.on_set_audio_track(move |index| {
        let Some(&Some(id)) = chosen.audio.borrow().get(index.max(0) as usize) else {
            return;
        };
        player.later("audio track", move |player| {
            player.set_audio_track(Some(id))
        });
    });

    let chosen = Rc::clone(settings);
    let keep_now = Rc::clone(&keep);
    window.on_set_decoder(move |index| {
        let index = (index.max(0) as usize).min(DECODERS.len() - 1);
        chosen.decoder.set(index);
        keep_now();
        player.later("decoder", move |player| player.set_hwdec(DECODERS[index]));
    });

    // ---- the keys that change something with no control of its own -------

    let weak = window.as_weak();
    window.on_toggle_muted(move || {
        let Some(window) = weak.upgrade() else { return };
        // The window holds the truth: the player only learns of it later.
        let muted = !window.get_muted();
        window.set_muted(muted);
        player.later("mute", move |player| player.set_muted(muted));
        show_hint(
            &window,
            if muted {
                "🔇".to_owned()
            } else {
                format!("🔊 {}%", window.get_volume())
            },
        );
    });

    // Loudness from a key, by a step, or from the player's bar,
    // outright: the same change either way, said on screen only for the
    // first two — the bar shows its own level.
    let set_volume: Rc<SetVolume> = {
        let keep_now = Rc::clone(&keep);
        Rc::new(move |window: &MainWindow, volume: i64| {
            let volume = volume.clamp(0, 150);
            window.set_volume(i32::try_from(volume).unwrap_or(100));
            // Reaching for the volume means wanting to hear it.
            window.set_muted(false);
            player.later("volume", move |player| {
                player.set_volume(volume)?;
                player.set_muted(false)
            });
            keep_now();
        })
    };

    let weak = window.as_weak();
    let stepped = Rc::clone(&set_volume);
    window.on_adjust_volume(move |step| {
        let Some(window) = weak.upgrade() else { return };
        stepped(&window, i64::from(window.get_volume()) + i64::from(step));
        show_hint(&window, format!("🔊 {}%", window.get_volume()));
    });

    let weak = window.as_weak();
    window.on_set_volume(move |volume| {
        let Some(window) = weak.upgrade() else { return };
        set_volume(&window, i64::from(volume));
    });

    let chosen = Rc::clone(settings);
    let weak = window.as_weak();
    let keep_now = Rc::clone(&keep);
    window.on_adjust_speed(move |step| {
        let Some(window) = weak.upgrade() else { return };
        let next = SPEEDS
            .iter()
            .position(|rate| (*rate - chosen.speed.get()).abs() < f64::EPSILON)
            .map_or(SPEEDS.len() / 2, |at| {
                at.saturating_add_signed(step as isize)
                    .min(SPEEDS.len() - 1)
            });
        let speed = SPEEDS[next];

        chosen.speed.set(speed);
        keep_now();
        player.later("speed", move |player| player.set_speed(speed));
        show_hint(&window, format_speed(speed));
    });

    window.on_step_frame(move |forward| {
        player.later("frame step", move |player| player.step_frame(forward));
    });

    // Fast while held, then back to whatever the menu says. The menu's speed
    // is not touched, so the hold is never kept or shown as the choice.
    let chosen = Rc::clone(settings);
    let weak = window.as_weak();
    window.on_hold_speed(move |holding| {
        let Some(window) = weak.upgrade() else { return };
        let speed = if holding {
            HOLD_SPEED.max(chosen.speed.get())
        } else {
            chosen.speed.get()
        };
        player.later("hold speed", move |player| player.set_speed(speed));
        if holding {
            show_hint(&window, format!("{} ▶▶", format_speed(speed)));
        }
    });

    let weak = window.as_weak();
    window.on_screenshot(move |with_subtitles| {
        let Some(window) = weak.upgrade() else { return };
        let ru = window.get_lang() == "ru";
        let Some(dir) = screenshots_dir() else {
            return;
        };
        let at = player.status().position.unwrap_or_default().as_secs();
        let stem = anirust_download::safe_stem(&format!(
            "{} - {:02} - {:02}m{:02}s{}",
            window.get_release_title(),
            window.get_current_episode(),
            at / 60,
            at % 60,
            if with_subtitles { "" } else { " (clean)" },
        ));
        let path = dir.join(format!("{stem}.png"));
        // Taken on the player's thread, and said on screen once it is done.
        let weak = window.as_weak();
        player.later("screenshot", move |player| {
            let saved = std::fs::create_dir_all(&dir)
                .map_err(anyhow::Error::from)
                .and_then(|()| Ok(player.screenshot(&path, with_subtitles)?));
            let line = match saved {
                Ok(()) => {
                    tracing::info!(path = %path.display(), with_subtitles, "screenshot saved");
                    format!(
                        "📷 {}",
                        if ru {
                            "Снимок сохранён"
                        } else {
                            "Screenshot saved"
                        }
                    )
                }
                Err(error) => {
                    tracing::warn!(%error, path = %path.display(), "screenshot failed");
                    if ru {
                        "Снимок не сохранился"
                    } else {
                        "The screenshot failed"
                    }
                    .to_owned()
                }
            };
            let _ = weak.upgrade_in_event_loop(move |window| show_hint(&window, line));
            Ok(())
        });
    });

    window.on_open_screenshots_folder(|| {
        let Some(dir) = screenshots_dir() else { return };
        match std::fs::create_dir_all(&dir) {
            Ok(()) => desktop::open_folder(&dir),
            Err(error) => tracing::warn!(%error, dir = %dir.display(), "no screenshots folder"),
        }
    });

    window.on_open_fonts_folder(|| {
        let Some(dir) = subtitle_fonts_dir() else {
            return;
        };
        match std::fs::create_dir_all(&dir) {
            Ok(()) => desktop::open_folder(&dir),
            Err(error) => tracing::warn!(%error, dir = %dir.display(), "no subtitle fonts folder"),
        }
    });

    let chosen = Rc::clone(settings);
    let weak = window.as_weak();
    window.on_step_audio_delay(move |direction| {
        let Some(window) = weak.upgrade() else { return };
        let delay = step_delay(chosen.audio_delay.get(), direction);
        // The measurement starts over from the delay the viewer picks: what
        // was added to answer a drift belongs to the old delay.
        chosen.reset_sync();
        player.later("audio delay", move |player| player.set_audio_delay(delay));
        chosen.audio_delay.set(delay);
        let ru = window.get_lang() == "ru";
        let what = if ru { "Звук" } else { "Audio" };
        show_hint(&window, format!("{what} {}", format_delay(delay, ru)));
    });

    let chosen = Rc::clone(settings);
    let weak = window.as_weak();
    window.on_step_subtitle_delay(move |direction| {
        let Some(window) = weak.upgrade() else { return };
        let delay = step_delay(chosen.subtitle_delay.get(), direction);
        player.later("subtitle delay", move |player| {
            player.set_subtitle_delay(delay)
        });
        chosen.subtitle_delay.set(delay);
        let ru = window.get_lang() == "ru";
        let what = if ru { "Субтитры" } else { "Subtitles" };
        show_hint(&window, format!("{what} {}", format_delay(delay, ru)));
    });

    let chosen = Rc::clone(settings);
    let keep_now = Rc::clone(&keep);
    window.on_toggle_normalize(move || {
        let on = !chosen.normalize.get();
        player.later("loudness normalisation", move |player| {
            player.set_loudness_normalization(on)
        });
        chosen.normalize.set(on);
        keep_now();
    });

    let chosen = Rc::clone(settings);
    let keep_now = Rc::clone(&keep);
    window.on_set_subtitle_scale(move |index| {
        let index = (index.max(0) as usize).min(SUBTITLE_SCALES.len() - 1);
        player.later("subtitle size", move |player| {
            player.set_subtitle_scale(SUBTITLE_SCALES[index])
        });
        chosen.subtitle_scale.set(index);
        keep_now();
    });

    let chosen = Rc::clone(settings);
    let keep_now = Rc::clone(&keep);
    let weak = window.as_weak();
    window.on_set_frame_rate(move |index| {
        let index = (index.max(0) as usize).min(TargetRate::ALL.len());
        // The two temporal effects do not stack: RIFE draws frames, mpv's
        // interpolation blends them. RIFE wins when it is asked for.
        if index > 0 && chosen.interpolation.get() {
            chosen.interpolation.set(false);
            player.later("interpolation", |player| player.set_interpolation(false));
            if let Some(window) = weak.upgrade() {
                window.set_interpolation(false);
            }
        }
        chosen.frame_rate.set(index);
        keep_now();
        chosen.apply_generation(player);
    });

    let chosen = Rc::clone(settings);
    let keep_now = Rc::clone(&keep);
    window.on_toggle_adaptive(move || {
        chosen.adaptive.set(!chosen.adaptive.get());
        chosen.watch.borrow_mut().reset();
        keep_now();
    });

    let chosen = Rc::clone(settings);
    let keep_now = Rc::clone(&keep);
    let weak = window.as_weak();
    window.on_set_neural_engine(move |index| {
        chosen
            .engine
            .set(engine_kept(index.max(0) as usize, &chosen.offered));
        chosen.runtime_offer.set(false);
        chosen.runtime_update_failed.set(false);
        chosen.fetch_latest.set(false);
        if let Some(window) = weak.upgrade() {
            window.set_runtime_error("".into());
            window.set_runtime_offer(false);
            chosen.show_engine(&window);
        }
        keep_now();
        chosen.apply_effects(player);
    });

    let chosen = Rc::clone(settings);
    let keep_now = Rc::clone(&keep);
    let weak = window.as_weak();
    window.on_toggle_neural_upscale(move || {
        let Some(window) = weak.upgrade() else { return };
        if !chosen.on_mlrt() {
            if chosen.engine.get() == 0 && preferred != 0 {
                chosen.engine.set(preferred);
                chosen.show_engine(&window);
                keep_now();
                chosen.apply_effects(player);
            }
            if !chosen.on_mlrt() {
                if chosen.backend().is_none() {
                    show_hint(
                        &window,
                        if window.get_lang() == "ru" {
                            "Выберите движок для видеокарты в меню «Нейросети»."
                        } else {
                            "Choose an engine for your GPU in the Neural networks menu."
                        }
                        .to_owned(),
                    );
                } else {
                    window.set_runtime_error("".into());
                    window.set_runtime_prompt_upscale(true);
                    window.set_neural_prompt(true);
                }
                return;
            }
            chosen.neural_upscale.set(true);
        } else {
            chosen.neural_upscale.set(!chosen.neural_upscale.get());
        }
        window.set_neural_upscale(chosen.neural_upscale.get());
        keep_now();
        chosen.apply_effects(player);
    });

    let chosen = Rc::clone(settings);
    let keep_now = Rc::clone(&keep);
    window.on_set_neural_upscale(move |on| {
        if chosen.neural_upscale.replace(on) != on {
            keep_now();
            chosen.apply_effects(player);
        }
    });

    // Which network doubles the picture. Changing it tears the VapourSynth
    // script down and writes it again — the network is picked when the script
    // is made, not when a frame goes through it.
    let fetch_light: Rc<dyn Fn()> = {
        let chosen = Rc::clone(settings);
        let http = app.http.clone();
        let fetching = Rc::new(Cell::new(false));
        Rc::new(move || {
            let engine_there = chosen.mlrt.borrow()[backend_index(Backend::TensorRt)].is_some();
            if !engine_there
                || fetching.get()
                || anirust_player::frames::light_upscale::installed().is_some()
            {
                return;
            }
            fetching.set(true);
            let chosen = Rc::clone(&chosen);
            let fetching = Rc::clone(&fetching);
            tasks::spawn(runtimes::fetch_light_upscale(http.clone()), move |result| {
                fetching.set(false);
                match result {
                    Ok(_) => {
                        if chosen.neural_upscale.get() {
                            chosen.apply_generation(player);
                        }
                    }
                    Err(error) => {
                        tracing::warn!(%error, "the light upscaling network was not fetched");
                    }
                }
            });
        })
    };

    let chosen = Rc::clone(settings);
    let keep_now = Rc::clone(&keep);
    let fetching = Rc::clone(&fetch_light);
    window.on_set_upscale_network(move |index| {
        let choice = UpscaleNetwork::at(index.max(0) as usize);
        if chosen.upscale_network.replace(choice.index() as usize) != choice.index() as usize {
            keep_now();
            // Picking the fetched network is the moment to fetch it: nothing
            // downloads it behind the viewer's back, and until it is there the
            // script falls back to Real-ESRGAN on its own. Auto needs it too,
            // because one of the two networks it measures is that one.
            if matches!(choice, UpscaleNetwork::Anime | UpscaleNetwork::Auto) {
                fetching();
            }
            chosen.apply_effects(player);
        }
    });

    // Fetched when the viewer asks for it, or now if that is what they chose.
    // Auto measures it as well, so it needs it in place before the child runs.
    if matches!(
        UpscaleNetwork::at(settings.upscale_network.get()),
        UpscaleNetwork::Anime | UpscaleNetwork::Auto
    ) {
        fetch_light();
    }

    // A vendor's runtime, fetched from the vendor when asked. The line on
    // screen follows the download; once it is in, the engine starts using it.
    let chosen = Rc::clone(settings);
    let http = app.http.clone();
    let weak = window.as_weak();
    let fetch_light_after = Rc::clone(&fetch_light);
    let keep_now = Rc::clone(&keep);
    window.on_fetch_runtime(move |enable_upscale| {
        let Some(backend) = chosen.backend() else {
            return;
        };
        let Some(window) = weak.upgrade() else { return };
        if chosen.runtime_fetching.replace(true) {
            chosen.fetch_latest.set(false);
            return;
        }
        let latest = chosen.fetch_latest.replace(false);
        let ru = window.get_lang() == "ru";
        window.set_runtime_error("".into());
        let downloadable = latest || (!chosen.on_mlrt() && window.get_engine_fetchable());
        chosen.runtime_fetch_backend.set(Some(backend));
        *chosen.runtime_fetch_version.borrow_mut() = window.get_runtime_latest().into();
        chosen.runtime_fetch_is_update.set(latest);
        chosen.runtime_progress.set(-1.0);
        chosen.runtime_unpacking.set(false);
        chosen.runtime_update_failed.set(false);
        if latest {
            // A new update replaces any restart card still waiting.
            chosen.runtime_restart_hidden.set(true);
        }
        if downloadable {
            window.set_runtime_fetch(
                if ru {
                    "Подключаюсь…"
                } else {
                    "Connecting…"
                }
                .into(),
            );
        }
        chosen.show_runtime_check(&window);

        let (send, mut receive) = tokio::sync::mpsc::unbounded_channel::<runtimes::Progress>();
        let report_window = weak.clone();
        let reporter = slint::spawn_local(async move {
            while let Some(progress) = receive.recv().await {
                let Some(window) = report_window.upgrade() else {
                    return;
                };
                match progress {
                    runtimes::Progress::Fetching { done, total } => {
                        #[allow(clippy::cast_precision_loss)]
                        let fraction = total
                            .filter(|total| *total > 0)
                            .map_or(-1.0, |total| (done as f64 / total as f64) as f32);
                        window.set_runtime_update_progress(fraction);
                        window.set_runtime_card_state("downloading".into());
                    }
                    runtimes::Progress::Unpacking => {
                        window.set_runtime_update_progress(1.0);
                        window.set_runtime_card_state("installing".into());
                    }
                }
                window.set_runtime_fetch(describe_fetch(progress, ru).into());
            }
        });

        let chosen = Rc::clone(&chosen);
        let weak = weak.clone();
        let name = backend_name(backend);
        let fetch_light = Rc::clone(&fetch_light_after);
        let keep_now = Rc::clone(&keep_now);
        let http = http.clone();
        tasks::spawn(
            async move {
                if downloadable {
                    let report = move |progress| {
                        let _ = send.send(progress);
                    };
                    if latest {
                        runtimes::fetch_latest(http, backend, report).await?;
                    } else {
                        runtimes::fetch(http, backend, report).await?;
                    }
                }
                Ok::<(), String>(())
            },
            move |result| {
                if let Ok(reporter) = reporter {
                    reporter.abort();
                }
                chosen.runtime_fetching.set(false);
                chosen.runtime_fetch_backend.set(None);
                chosen.runtime_fetch_version.borrow_mut().clear();
                chosen.runtime_fetch_is_update.set(false);
                chosen.runtime_progress.set(-1.0);
                chosen.runtime_unpacking.set(false);
                let Some(window) = weak.upgrade() else { return };
                window.set_runtime_fetch("".into());
                chosen.refresh_mlrt();
                let selected = chosen.backend() == Some(backend);
                let ready =
                    result.is_ok() && chosen.mlrt.borrow()[backend_index(backend)].is_some();
                if ready {
                    if latest {
                        let installed = runtimes::installed_version(backend)
                            .unwrap_or_else(|| window.get_runtime_latest().to_string());
                        *chosen.runtime_restart.borrow_mut() = Some((backend, installed));
                        chosen.runtime_restart_hidden.set(false);
                    }
                } else if latest {
                    chosen.runtime_update_failed.set(true);
                }
                chosen.show_engine(&window);
                if ready {
                    chosen.runtime_offer.set(false);
                    window.set_runtime_offer(false);
                    if selected {
                        window.set_neural_prompt(false);
                        if enable_upscale {
                            chosen.neural_upscale.set(true);
                            window.set_neural_upscale(true);
                            keep_now();
                        }
                        chosen.apply_effects(player);
                    }
                    fetch_light();
                    show_hint(
                        &window,
                        if ru {
                            if latest {
                                format!("{name} обновлён — перезапустите AniRust")
                            } else {
                                format!("{name} готов")
                            }
                        } else if latest {
                            format!("{name} updated — restart AniRust")
                        } else {
                            format!("{name} is ready")
                        },
                    );
                    // The check that found the old version (or none) is stale
                    // now: ask again so the row names what is on disk and a
                    // mismatch clears.
                    window.invoke_check_runtime_version();
                    return;
                }
                if let Err(error) = &result {
                    tracing::warn!(%error, ?backend, "the runtime was not fetched");
                }
                let message = match (result.as_ref().err(), ru) {
                    (Some(error), true) => format!("Не удалось скачать {name}: {error}"),
                    (Some(error), false) => format!("Could not download {name}: {error}"),
                    (None, true) => format!("{name} пока не найден."),
                    (None, false) => format!("{name} was not found."),
                };
                if latest || selected {
                    window.set_runtime_error(message.as_str().into());
                }
                if !selected || !window.get_neural_prompt() {
                    show_hint(&window, message);
                }
            },
        );
    });

    // A newer vendor runtime: TensorRT-RTX updates within its 1.x ABI;
    // MIGraphX goes through the distribution's package manager.
    let chosen = Rc::clone(settings);
    let weak = window.as_weak();
    window.on_update_runtime(move || {
        let Some(window) = weak.upgrade() else { return };
        let Some(backend) = chosen.backend() else {
            return;
        };
        match backend {
            Backend::MigraphX => window.invoke_install_migraphx(),
            Backend::TensorRt => {
                chosen.runtime_update_failed.set(false);
                chosen.fetch_latest.set(true);
                window.invoke_fetch_runtime(false);
            }
            Backend::OpenVino => {}
        }
    });

    window.on_restart_app(move || match update::relaunch() {
        Ok(()) => {
            let _ = slint::quit_event_loop();
        }
        Err(error) => tracing::warn!(%error, "could not restart AniRust"),
    });

    let chosen = Rc::clone(settings);
    let weak = window.as_weak();
    let prefs = Rc::clone(&app.prefs);
    window.on_dismiss_runtime_update(move || {
        let Some(window) = weak.upgrade() else { return };
        if chosen.runtime_restart.borrow().is_some() {
            chosen.runtime_restart_hidden.set(true);
            chosen.show_runtime_check(&window);
            return;
        }
        if chosen.runtime_update_failed.get() {
            chosen.runtime_update_failed.set(false);
            chosen.show_runtime_check(&window);
            return;
        }
        let Some(backend) = chosen.backend() else {
            return;
        };
        let mut kept = prefs.get();
        kept.dismissed_engine_update =
            engine_update_key(backend, window.get_runtime_latest().as_str());
        prefs.set(kept);
        kept.save();
        chosen.runtime_offer.set(false);
        window.set_runtime_offer(false);
        chosen.show_runtime_check(&window);
    });

    let chosen = Rc::clone(settings);
    let weak = window.as_weak();
    window.on_install_migraphx(move || {
        let Some(window) = weak.upgrade() else { return };
        if chosen.backend() != Some(Backend::MigraphX) || window.get_migraphx_installer_open() {
            return;
        }
        let Some(mut terminal) = runtimes::open_migraphx_installer() else {
            window.invoke_open_link(runtimes::MIGRAPHX_GUIDE.into());
            return;
        };
        window.set_migraphx_installer_open(true);
        let chosen = Rc::clone(&chosen);
        let weak = weak.clone();
        tasks::spawn(
            async move { tokio::task::spawn_blocking(move || terminal.wait()).await },
            move |_| {
                let Some(window) = weak.upgrade() else { return };
                window.set_migraphx_installer_open(false);
                if chosen.backend() == Some(Backend::MigraphX) {
                    chosen.runtime_offer.set(false);
                    window.set_runtime_offer(false);
                    if Mlrt::find(Backend::MigraphX).is_some() {
                        window.invoke_fetch_runtime(
                            window.get_neural_prompt() && window.get_runtime_prompt_upscale(),
                        );
                    }
                    window.invoke_check_runtime_version();
                }
            },
        );
    });

    let chosen = Rc::clone(settings);
    let keep_now = Rc::clone(&keep);
    window.on_set_rife_model(move |index| {
        let index = (index.max(0) as usize).min(RifeModel::ALL.len() - 1);
        chosen.rife_model.set(index);
        keep_now();
        if chosen.frame_rate.get() > 0 {
            chosen.apply_generation(player);
        }
    });

    let chosen = Rc::clone(settings);
    let keep_now = Rc::clone(&keep);
    window.on_set_picture(move |index| {
        let index = (index.max(0) as usize).min(PictureAdjust::PRESETS.len() - 1);
        if let Err(error) = player.set_picture(PictureAdjust::PRESETS[index]) {
            tracing::warn!(%error, index, "colour preset change failed");
            return;
        }
        chosen.picture.set(index);
        keep_now();
    });

    let chosen = Rc::clone(settings);
    let keep_now = Rc::clone(&keep);
    window.on_toggle_ass_override(move || {
        let on = !chosen.ass_override.get();
        if let Err(error) = player.set_ass_override(on) {
            tracing::warn!(%error, on, "ASS override change failed");
            return;
        }
        chosen.ass_override.set(on);
        keep_now();
    });

    // Files someone picks: another dub, or subtitles for the episode. Each
    // becomes a track of this episode and is shown at once.
    let weak = window.as_weak();
    window.on_load_audio_file(move || {
        let weak = weak.clone();
        let picked = slint::spawn_local(async move {
            let Some(file) = rfd::AsyncFileDialog::new()
                .add_filter(
                    "Audio",
                    &[
                        "mka", "aac", "ac3", "eac3", "flac", "m4a", "mp3", "ogg", "opus", "wav",
                    ],
                )
                .pick_file()
                .await
            else {
                return;
            };
            let Some(window) = weak.upgrade() else { return };
            if let Err(error) = player.load_audio_file(file.path()) {
                tracing::warn!(%error, "the audio file was not loaded");
                show_hint(&window, "✕".to_owned());
            }
        });
        if let Err(error) = picked {
            tracing::warn!(%error, "the file picker did not open");
        }
    });

    let weak = window.as_weak();
    window.on_load_subtitle_file(move || {
        let weak = weak.clone();
        let picked = slint::spawn_local(async move {
            let Some(file) = rfd::AsyncFileDialog::new()
                .add_filter("Subtitles", &["ass", "ssa", "srt", "vtt", "sub", "sup"])
                .pick_file()
                .await
            else {
                return;
            };
            let Some(window) = weak.upgrade() else { return };
            if let Err(error) = player.load_subtitle_file(file.path()) {
                tracing::warn!(%error, "the subtitle file was not loaded");
                show_hint(&window, "✕".to_owned());
            }
        });
        if let Err(error) = picked {
            tracing::warn!(%error, "the file picker did not open");
        }
    });

    let chosen = Rc::clone(settings);
    let weak = window.as_weak();
    window.on_toggle_repeat(move || {
        let Some(window) = weak.upgrade() else { return };
        let on = !chosen.repeat.get();
        if let Err(error) = player.set_loop(on) {
            tracing::warn!(%error, on, "repeat change failed");
            return;
        }
        chosen.repeat.set(on);
        window.set_repeat(on);
        let ru = window.get_lang() == "ru";
        show_hint(
            &window,
            match (on, ru) {
                (true, true) => "Повтор серии включён",
                (true, false) => "Repeating the episode",
                (false, true) => "Повтор серии выключен",
                (false, false) => "Not repeating",
            }
            .to_owned(),
        );
    });

    // Off and back on, keeping whichever track was last chosen rather than
    // always landing on the first one.
    let chosen = Rc::clone(settings);
    let weak = window.as_weak();
    window.on_toggle_captions(move || {
        let Some(window) = weak.upgrade() else { return };
        let tracks = chosen.subtitles.borrow();
        if tracks.len() < 2 {
            show_hint(&window, "CC —".to_owned());
            return;
        }

        let showing = player.current_track(TrackKind::Subtitle).is_some();
        let wanted = if showing {
            None
        } else {
            chosen
                .last_subtitle
                .get()
                .or_else(|| tracks.iter().flatten().copied().next())
        };
        if showing {
            chosen
                .last_subtitle
                .set(player.current_track(TrackKind::Subtitle));
        }

        if let Err(error) = player.set_subtitle_track(wanted) {
            tracing::warn!(%error, "caption toggle failed");
            return;
        }
        show_hint(
            &window,
            if wanted.is_some() { "CC" } else { "CC off" }.to_owned(),
        );
    });

    let weak = window.as_weak();
    window.on_toggle_fullscreen(move || {
        let Some(window) = weak.upgrade() else { return };
        let next = !window.get_fullscreen();
        window.set_fullscreen(next);
        window.window().set_fullscreen(next);
        // Filling the screen with a window that still boxes the picture into
        // one corner of itself is not what the button promises.
        window.set_theatre(next);
    });

    // Closing the player stops decoding: a stream running behind a screen
    // nobody is looking at costs bandwidth for nothing.
    let bridge = Rc::clone(bridge);
    let app = Rc::clone(app);
    let weak = window.as_weak();
    window.on_close_player(move || {
        bridge.stop();
        app.now_playing.borrow_mut().take();
        app.settings.reset_sync();
        app.settings.seek_resume.set(false);
        app.settings.seek_since.set(None);
        app.settings.pause_wanted.set(None);

        let Some(window) = weak.upgrade() else { return };
        app.invalidate_play(&window);
        window.set_playing(false);
        window.set_current_episode(0);
        window.set_state("idle".into());
        window.set_has_video(false);
        // Out of theatre and full screen too: they are ways of watching, and
        // with nothing to watch they left an empty player filling the window.
        window.set_theatre(false);
        if window.get_fullscreen() {
            window.set_fullscreen(false);
            window.window().set_fullscreen(false);
        }
        if window.get_screen() == "local-playback" {
            window.set_screen("home".into());
        }
    });

    advance
}

/// The previous and next episode buttons.
///
/// Both do the same thing with a different neighbour, so they are built from
/// one closure rather than written twice.
fn wire_stepping(window: &MainWindow, app: &Rc<App>) -> Rc<dyn Fn()> {
    let stepper = |forward: bool| {
        let weak = window.as_weak();
        let app = Rc::clone(app);

        move || {
            let Some(window) = weak.upgrade() else { return };
            if window.get_screen() != "release" {
                return;
            }
            let current = window.get_current_episode();
            let neighbour = {
                let state = app.release.borrow();
                if forward {
                    state.next_after(current)
                } else {
                    state.previous_before(current)
                }
            };

            match neighbour {
                Some(position) => play(&window, &app, position),
                None => tracing::debug!(current, forward, "no episode that way"),
            }
        }
    };

    window.on_previous_episode(stepper(false));

    let advance: Rc<dyn Fn()> = Rc::new(stepper(true));
    window.on_next_episode({
        let advance = Rc::clone(&advance);
        move || advance()
    });
    advance
}

/// Mirrors the player's state into the window, four times a second.
///
/// Fast enough that a clock and a progress bar look alive, slow enough that it
/// costs nothing next to rendering. The video itself is not driven from here —
/// that runs at display rate in the video bridge.
/// Keeps mpv told the refresh rate of the monitor the window is on.
///
/// Checked on every status tick — cheap — because the window can be dragged
/// to another monitor. When the rate changes while frames are generated at
/// the screen's rate, the script is written again so it aims at the new one.
fn follow_display(window: &MainWindow, player: &Player, settings: &Settings) {
    let Some(fps) = desktop::refresh_rate(window.window()) else {
        return;
    };
    let changed = settings
        .display_fps
        .get()
        .is_none_or(|known| (known - fps).abs() > 0.5);
    if !changed {
        return;
    }
    settings.display_fps.set(Some(fps));
    window.set_display_fps(fps.round() as i32);
    // Queued ahead of any script that reads it.
    player.later("display rate", move |player| {
        player.set_display_fps(Some(fps))
    });
    tracing::info!(fps, "display rate");
    if settings.frame_rate.get() >= adapt::RATE_DISPLAY {
        settings.apply_generation(player);
    }
}

/// Holds the sound while a seek rebuilds the neural filters.
///
/// mpv tears the VapourSynth graph down on every seek and evaluates the script
/// again at the new frame; with TensorRT that takes seconds. The audio side
/// is ready long before the picture is, and `--video-sync=audio` plays it, so
/// the viewer hears the new place while still looking at the old one — the
/// desync that is only ever obvious right after a seek. Pausing first, then
/// starting again once a frame has actually been drawn for the new place,
/// keeps the two together and loses nothing of the episode.
///
/// Without the neural filters a seek is quick and mpv catches up by itself,
/// so nothing is paused.
fn begin_seek(
    player: &Player,
    bridge: &VideoBridge,
    settings: &Settings,
    target: Option<Duration>,
) {
    if !settings.neural_picture() || target.is_none() {
        return;
    }
    settings.seek_since.set(Some(std::time::Instant::now()));
    settings.seek_frame_mark.set(Some(bridge.frames_drawn()));
    settings.seek_target.set(target);
    if player.status().state == PlaybackState::Playing {
        settings.seek_resume.set(true);
        settings.pause_wanted.set(Some((
            true,
            PlaybackState::Playing,
            std::time::Instant::now(),
        )));
        player.later("pause for the seek", |player| player.set_paused(true));
    }
}

/// Starts playback again once the seek has a picture, or gives up waiting.
///
/// The clock is the signal: after a paused seek it reads the new place only
/// when a frame for it has gone through the chain, and the frame counter
/// confirms that at least one frame reached the surface after the seek was
/// asked for. A seek with nothing to wait for is not paused at all.
fn resume_after_seek(
    player: &Player,
    bridge: &VideoBridge,
    status: &anirust_player::Status,
    settings: &Settings,
) {
    /// Long enough for a TensorRT engine at a new resolution to load, short
    /// enough that a stuck seek does not leave the picture paused for ever.
    const GIVE_UP: Duration = Duration::from_secs(20);
    /// As close as a clock gets to the place that was asked for: an exact
    /// seek lands within a frame or two, and a keyframe-accurate one within
    /// a second of the target.
    const ARRIVED: Duration = Duration::from_secs(1);

    if !settings.seek_resume.get() {
        return;
    }
    let drawn = settings
        .seek_frame_mark
        .get()
        .is_some_and(|mark| bridge.frames_drawn() > mark);
    let arrived = settings
        .seek_target
        .get()
        .zip(status.position)
        .is_some_and(|(target, at)| at.abs_diff(target) < ARRIVED);
    let waited = settings
        .seek_since
        .get()
        .is_some_and(|since| since.elapsed() > GIVE_UP);
    if !(drawn && arrived && status.state == PlaybackState::Paused) && !waited {
        return;
    }

    settings.seek_resume.set(false);
    settings.seek_target.set(None);
    settings.seek_frame_mark.set(None);
    settings.seek_since.set(None);
    if drawn && arrived {
        tracing::debug!("the picture is at the seek target; starting");
    } else {
        tracing::warn!(
            ?status.position,
            "no frame came back for the seek in time; starting anyway"
        );
    }
    // The button says "playing" from the moment this is queued: the core may
    // still be rebuilding the filters, and mpv will not answer for seconds.
    settings
        .pause_wanted
        .set(Some((false, status.state, std::time::Instant::now())));
    player.later("resume after the seek", |player| player.set_paused(false));
}

/// Answers a drift between sound and picture that mpv could not.
///
/// mpv times the frames against the sound, so a drift that survives is either
/// the output's own latency — Bluetooth headphones, most often — or two clocks
/// that disagree. Left alone it lasts the whole episode, so the sound is moved
/// with `audio-delay`: on top of whatever the viewer set by hand, never
/// instead of it, and never saved as their choice.
///
/// The sign is mpv's own: `avsync` is positive when the audio is ahead, and a
/// positive delay holds the sound back. One step is applied at a time, and a
/// step that makes the drift larger is undone and no further one attempted —
/// obeying a sign that is wrong for someone's output would walk the sound away
/// instead of back.
fn correct_sync(player: &Player, status: &anirust_player::Status, settings: &Settings) {
    /// Below this the drift is smaller than anyone can notice in speech.
    const THRESHOLD: f64 = 0.08;
    /// How long a drift has to stay for before it is believed. The first
    /// moments after a seek or a load are settling, not drifting.
    const STABLE: Duration = Duration::from_secs(2);
    /// The largest step one correction takes, so a bad measurement moves the
    /// sound by a little rather than throwing it to the other side.
    const STEP_LIMIT: f64 = 0.25;

    let mut fix = settings.sync.borrow_mut();
    if fix.refused || status.state != PlaybackState::Playing {
        fix.seen = None;
        return;
    }
    let Some(drift) = status.avsync else {
        fix.seen = None;
        return;
    };
    if drift.abs() < THRESHOLD {
        fix.seen = None;
        return;
    }
    let Some(since) = fix.seen else {
        fix.seen = Some(std::time::Instant::now());
        return;
    };
    if since.elapsed() < STABLE {
        return;
    }
    fix.seen = None;

    if fix.step != 0.0 && drift.abs() > fix.before + 0.02 {
        fix.applied -= fix.step;
        fix.refused = true;
        tracing::warn!(
            drift,
            step = fix.step,
            "the A/V correction went the wrong way; leaving the sound alone"
        );
    } else {
        let step = drift.clamp(-STEP_LIMIT, STEP_LIMIT);
        fix.applied += step;
        fix.step = step;
        fix.before = drift.abs();
        tracing::info!(
            drift,
            applied = fix.applied,
            "moving the sound back to the picture"
        );
    }

    let total = fix.applied;
    let manual = settings.audio_delay.get();
    drop(fix);
    player.later("A/V correction", move |player| {
        player.set_audio_delay(manual + total)
    });
}

/// Lowers the load a step when the machine is dropping frames, if allowed.
///
/// Only plain playback is judged — not a pause, not buffering — and only when
/// something heavy is on. The step is applied at once, kept in the
/// preferences when they are kept, and said on screen.
fn keep_up(
    window: &MainWindow,
    player: &Player,
    status: &anirust_player::Status,
    settings: &Settings,
    prefs: &Cell<preferences::Preferences>,
) {
    let load = settings.load();
    let mut watch = settings.watch.borrow_mut();
    if !settings.adaptive.get() || status.state != PlaybackState::Playing || !load.is_enhanced() {
        watch.reset();
        return;
    }
    let now = std::time::Instant::now();
    if !watch.falling_behind(now, status.dropped_frames) {
        return;
    }
    let Some(step) = load.next_step() else {
        return;
    };
    let lowered = load.after(step);
    tracing::warn!(
        ?step,
        ?load,
        ?lowered,
        "frames are dropping; lowering the load"
    );
    settings.set_load(lowered);
    settings.apply_effects(player);
    watch.settle(now);

    let mut all = prefs.get();
    if all.player.remember {
        all.player.upscale_mode = lowered.upscale_mode;
        all.player.upscale_quality = lowered.upscale_quality;
        all.player.frame_rate = lowered.frame_rate;
        all.player.rife_model = lowered.rife_model;
        all.player.rife_height = lowered.rife_height;
        all.player.neural_upscale = settings.neural_upscale.get();
        prefs.set(all);
        all.save();
    }
    show_hint(window, step.notice(window.get_lang() == "ru").to_owned());
}

/// Tells Discord what is on screen.
///
/// Called on every status tick, and left to the presence thread to drop what
/// has not changed. The player's own duration wins over the service's: the
/// file may carry an ending the catalogue does not know about, and a clock
/// that stops before the credits is worse than one that runs a minute over.
fn update_presence(window: &MainWindow, app: &App, status: Option<&anirust_player::Status>) {
    let russian = window.get_lang() == "ru";
    let now = app.now_playing.borrow();
    let Some(now) = now.as_ref().filter(|_| window.get_playing()) else {
        app.presence.show(discord::Activity::browsing(russian));
        return;
    };

    let (position, duration, paused) = status.map_or((Duration::ZERO, None, false), |status| {
        let position = status.position.unwrap_or_default();
        // A stream still being found has no clock yet; the service's runtime
        // starts it once mpv has something to read.
        let duration =
            status
                .duration
                .filter(|total| !total.is_zero())
                .or(if position > Duration::ZERO {
                    now.duration
                } else {
                    None
                });
        (position, duration, status.state == PlaybackState::Paused)
    });

    let show_poster = status.is_some_and(|status| {
        status.loaded
            && matches!(
                status.state,
                PlaybackState::Playing | PlaybackState::Paused | PlaybackState::Buffering
            )
    });
    app.presence.show(
        discord::Activity::watching(
            &now.title,
            &now.line,
            now.url.as_deref(),
            position,
            duration,
            paused,
            russian,
        )
        .with_poster(now.poster.as_deref().filter(|_| show_poster)),
    );
}

fn release_poster(release: &anirust_api::Release) -> Option<String> {
    let poster = release.poster_url();
    (!poster.is_empty()).then_some(poster)
}

/// Pushes what the menus and the settings page reflect, whether or not
/// anything is playing.
///
/// These used to be set only after the early return below, so the general
/// settings showed defaults — and hid whole rows, like frame generation —
/// until an episode was opened. They do not depend on a file, so they are
/// handed over every tick, before the file-specific half of the poll.
fn show_controls(window: &MainWindow, settings: &Settings) {
    let ru = window.get_lang() == "ru";
    window.set_speed_label(format_speed(settings.speed.get()).into());
    window.set_upscale(settings.upscale_mode.get() as i32);
    window.set_upscale_quality(settings.upscale_quality.get() as i32);
    window.set_audio_delay_label(format_delay(settings.audio_delay.get(), ru).into());
    window.set_subtitle_delay_label(format_delay(settings.subtitle_delay.get(), ru).into());
    window.set_normalize(settings.normalize.get());
    window.set_subtitle_scale(settings.subtitle_scale.get() as i32);
    window.set_ass_override(settings.ass_override.get());
    window.set_picture(settings.picture.get() as i32);
    window.set_frame_rate(settings.frame_rate.get() as i32);
    window.set_rife_model(settings.rife_model.get() as i32);
    window.set_frames_available(settings.rife.is_some() || settings.on_mlrt());
    window.set_neural_upscale(settings.on_mlrt() && settings.neural_upscale.get());
    window.set_upscale_network(settings.upscale_network.get() as i32);
    window.set_adaptive(settings.adaptive.get());
    window.set_interpolation(settings.interpolation.get());
    window.set_quality(settings.quality.get() as i32);
    window.set_decoder(settings.decoder.get() as i32);
}

/// Measures which upscaling network this machine can carry, once, when the
/// automatic choice is in force. The child does the measurement so playback
/// and the window never wait for it; this only starts it and notices the
/// answer.
fn ensure_auto_network(app: &Rc<App>, player: &Player) {
    let settings = &app.settings;
    if UpscaleNetwork::at(settings.upscale_network.get()) != UpscaleNetwork::Auto
        || !settings.neural_upscale.get()
        || !settings.on_mlrt()
    {
        return;
    }
    let engine = settings.engine.get();
    if settings.auto_engine.get() != engine {
        settings.auto_engine.set(engine);
        settings.auto_network.set(0);
        settings.auto_started.set(false);
    }
    if settings.auto_network.get() != 0 {
        return;
    }
    if let Some(choice) = bench::cached_auto_network(engine) {
        settings.auto_network.set(choice);
        settings.apply_effects(player);
        return;
    }
    if settings.auto_started.replace(true) {
        return;
    }
    bench::spawn_auto_network(engine);
}

fn drive_status(window: &MainWindow, app: &Rc<App>, advance: Rc<dyn Fn()>) -> slint::Timer {
    let player = app.bridge.player();
    ensure_auto_network(app, player);
    let app = Rc::clone(app);
    let prefs = Rc::clone(&app.prefs);
    let weak = window.as_weak();
    let settings = Rc::clone(&app.settings);
    let bridge = Rc::clone(&app.bridge);
    let state = Rc::clone(&app.release);
    let client = Rc::clone(&app.client);
    // Edge-triggered: mpv stays in `Ended` until something else is loaded, and
    // an episode should only be followed by the next one once.
    let was_ended = Cell::new(false);
    // Positions are written every few seconds rather than four times a second,
    // which would rewrite the file for nothing.
    let ticks = Cell::new(0u32);
    // Track menus are rebuilt only when the file's stream count changes:
    // building one reads seven properties per track, and the answer is the same
    // for the whole episode.
    let known_tracks = Cell::new(usize::MAX);
    // Whether the decoder has been looked at this run, for a VA-API driver
    // the GPU lacks: said once, not each episode.
    let decoder_judged = Cell::new(false);
    let power = playback_power::PlaybackPower::default();

    let timer = slint::Timer::default();
    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(250),
        move || {
            let Some(window) = weak.upgrade() else { return };

            // Before anything else: mpv should know the screen's rate by the
            // time an episode starts, not a tick after.
            follow_display(&window, player, &settings);

            // With nothing loaded there is nothing to mirror, and asking mpv
            // for properties it has no file for is pure waste. Discord is
            // still told the application is open, so the tick runs once more
            // below before returning.
            let status = window.get_playing().then(|| player.status());
            // A snapshot from the file the last episode left behind is not
            // this episode's progress. Its clock, bar and saved position are
            // all stale until mpv has loaded the URL this playback opened.
            let fresh = status.as_ref().is_some_and(|status| {
                if window.get_screen() == "local-playback" {
                    app.local_playback.borrow().as_ref().is_some_and(
                        |(opened, file_loads_before)| {
                            status_is_current(status, opened, *file_loads_before)
                        },
                    )
                } else {
                    app.playing
                        .borrow()
                        .as_ref()
                        .is_some_and(|active| active.owns(status))
                }
            });
            let shown = status.as_ref().filter(|_| fresh);
            power.update(
                window.window(),
                shown.is_some_and(|status| match status.state {
                    PlaybackState::Playing => true,
                    PlaybackState::Buffering => !player.is_paused().unwrap_or(false),
                    _ => false,
                }),
            );
            update_presence(&window, &app, shown);
            // Before the return below: a settings page is read with nothing
            // playing as often as during an episode.
            show_controls(&window, &settings);
            let Some(status) = status else {
                return;
            };
            if poll_torrent_start(&window, &app, &status) {
                return;
            }
            let generated = generated_fps(&status, &settings);
            check_filters(&window, &app, &status, &settings, generated, fresh);
            if window.get_screen() == "local-playback"
                && !status.loaded
                && status.load_failures != settings.local_load_failures.get()
            {
                window.invoke_close_player();
                window.set_download_playback_error(true);
                return;
            }
            if !fresh {
                // The next episode is still loading: an ended flag from the
                // file before must not suppress the next end-of-episode step.
                was_ended.set(false);
                bridge.set_advancing(false);
                return;
            }
            let position = status.position.unwrap_or_default();
            let duration = status.duration;
            if let Some((_, height)) = status.video_size
                && let Some(active) = app.playing.borrow().as_ref()
                && active.torrent.is_none()
                && active
                    .stream
                    .variants
                    .get(settings.quality.get())
                    .is_some_and(|variant| variant.height == 0)
            {
                let label = active.label(height);
                if label != window.get_source_label().as_str() {
                    window.set_source_label(label.into());
                }
            }

            // A seek in flight keeps reporting where it was for a moment.
            // While the bar holds the position the viewer picked, the clock
            // should not contradict it and jump back first.
            let scrubbing = window.get_scrubbing();
            if !scrubbing {
                window.set_position_text(format_time(position).into());
            }
            window.set_duration_text(
                duration
                    .map_or_else(|| "--:--".to_owned(), format_time)
                    .into(),
            );

            // The bar decides what to show: while a hand is on it, or while
            // the seek it asked for is still on its way, it holds the position
            // the viewer picked. Handing it the clock regardless is what lets
            // it see the seek land — withholding the clock until then would
            // leave it waiting for a value this very check is meant to feed.
            window.set_progress(fraction_of(position, duration));
            window.set_buffered(fraction_of(
                status.buffered_until.unwrap_or(position),
                duration,
            ));

            // The decoder mpv actually engaged, which is not always the one
            // asked for — worth showing rather than hiding.
            let hwdec = status.hwdec.clone();
            window.set_decoder_label(
                hwdec
                    .as_deref()
                    .map_or_else(|| "SW".to_owned(), str::to_uppercase)
                    .into(),
            );
            // Software decoding nobody chose: a missing driver is the usual
            // reason, and the label alone does not say so. Judged once the
            // episode has played a little, when mpv has settled on one.
            if !decoder_judged.get() && position > Duration::from_secs(2) {
                decoder_judged.set(true);
                if hwdec.is_none()
                    && DECODERS[settings.decoder.get()] != "no"
                    && let Some(missing) = gpus::missing_vaapi_driver()
                {
                    show_hint(
                        &window,
                        missing.advice(window.get_lang() == "ru").to_owned(),
                    );
                }
            }

            // Say what is being produced, not just what arrived: with
            // upscaling on, the picture leaving the renderer is larger than
            // the source, and reporting the source would understate it.
            explain_engine_build(&window, &settings);
            window.set_quality_label(
                quality_label(
                    status.video_size,
                    status.filtered_size,
                    bridge.rendered_size(),
                    generated,
                    window.get_lang() == "ru",
                )
                .into(),
            );

            let playback = status.state;
            // Idle while an episode is wanted is an episode still being
            // found and opened, which the viewer should see as loading
            // rather than as nothing to play.
            let shown = if playback == PlaybackState::Idle && window.get_playing() {
                "loading"
            } else {
                state_name(playback)
            };
            window.set_state(shown.into());
            // mpv answers a pause only once its core is free; while the neural
            // filters load it repeats the state the button was already showing.
            // Until it moves, the button keeps what the viewer asked for, so it
            // never claims to be playing something it is not.
            let paused_now = playback == PlaybackState::Paused;
            let shown_paused = match settings.pause_wanted.get() {
                Some((wanted, was, asked)) => {
                    let answered = paused_now == wanted;
                    let moved = playback != was && !playback.is_waiting();
                    let waited = asked.elapsed() > Duration::from_secs(20);
                    if answered || moved || waited {
                        settings.pause_wanted.set(None);
                        paused_now
                    } else {
                        wanted
                    }
                }
                None => paused_now,
            };
            window.set_paused(shown_paused);
            keep_up(&window, player, &status, &settings, &prefs);
            // The sound and the picture are compared here rather than in the
            // player: only the interface knows the delay the viewer set, which
            // a correction has to sit on top of.
            correct_sync(player, &status, &settings);
            // A seek with the neural filters on pauses until the picture for
            // the new place is there; this starts it again.
            resume_after_seek(player, &bridge, &status, &settings);
            // The render loop reads this instead of querying mpv on every
            // frame; a quarter-second of staleness costs nothing here.
            // A paused seek still needs frames asked for, or the picture for
            // the new place is never produced and the pause never ends.
            bridge.set_advancing(playback.is_active() || settings.seek_resume.get());

            // Not while a seek is in flight: the position reported then is the
            // one being left behind, and writing it down would move a saved
            // place backwards. And only for the episode this stream opened:
            // the UI may already name the next one while the old file's last
            // snapshot is still around.
            let episode_active = app
                .playing
                .borrow()
                .as_ref()
                .is_some_and(|active| active.episode == window.get_current_episode())
                && app.torrent_start.borrow().is_none();
            if window.get_screen() == "release" && episode_active && !scrubbing {
                remember(&state, &client, &window, position, duration, &ticks);
            }

            // Following on to the next episode is what a viewer who watched
            // one to the end was going to ask for anyway.
            if playback == PlaybackState::Ended
                && window.get_screen() == "release"
                && episode_active
            {
                if !was_ended.replace(true) {
                    tracing::info!("episode ended; going on to the next");
                    advance();
                }
            } else {
                was_ended.set(false);
            }

            show_tracks(&window, player, &status, &settings, &known_tracks);
        },
    );
    timer
}

/// Keeps the subtitle and audio menus in step with the file.
///
/// The lists themselves change only when a new file loads; which entry is
/// selected can change at any time, including from mpv's own defaults, so that
/// is read every tick.
fn show_tracks(
    window: &MainWindow,
    player: &'static Player,
    status: &anirust_player::Status,
    settings: &Rc<Settings>,
    known: &Cell<usize>,
) {
    let count = status.track_count;
    if settings.tracks_stale.replace(false) | (count != known.replace(count)) {
        let subtitles = menu_for(player, TrackKind::Subtitle, true);
        let audio = menu_for(player, TrackKind::Audio, false);

        window.set_subtitle_tracks(labels(&subtitles, window));
        window.set_audio_tracks(labels(&audio, window));

        *settings.subtitles.borrow_mut() = subtitles.iter().map(|(id, _)| *id).collect();
        *settings.audio.borrow_mut() = audio.iter().map(|(id, _)| *id).collect();
    }

    window.set_subtitle_track(index_of(
        &settings.subtitles.borrow(),
        status.subtitle_track,
    ));
    window.set_audio_track(index_of(&settings.audio.borrow(), status.audio_track));
}

/// The entries of one menu: an mpv id, and what to call it.
///
/// Subtitles get an "off" entry first, because turning them off is the most
/// common thing anyone does to them.
fn menu_for(
    player: &'static Player,
    kind: TrackKind,
    offer_off: bool,
) -> Vec<(Option<i64>, String)> {
    let mut entries: Vec<(Option<i64>, String)> = Vec::new();
    if offer_off {
        entries.push((None, String::new()));
    }
    entries.extend(
        player
            .tracks_of(kind)
            .into_iter()
            .map(|track: Track| (Some(track.id), track.label())),
    );
    entries
}

/// Menu labels, with the empty one standing for "off" in whichever language
/// the window is in.
fn labels(
    entries: &[(Option<i64>, String)],
    window: &MainWindow,
) -> slint::ModelRc<slint::SharedString> {
    let off: slint::SharedString = if window.get_lang() == "ru" {
        "Выкл".into()
    } else {
        "Off".into()
    };

    slint::ModelRc::new(slint::VecModel::from(
        entries
            .iter()
            .map(|(id, label)| match id {
                Some(_) => slint::SharedString::from(label.as_str()),
                None => off.clone(),
            })
            .collect::<Vec<_>>(),
    ))
}

/// Where a selected id sits in a menu, or 0 when it is not in it.
fn index_of(entries: &[Option<i64>], selected: Option<i64>) -> i32 {
    entries
        .iter()
        .position(|entry| *entry == selected)
        .unwrap_or(0) as i32
}

/// Writes the current position to the store, every few seconds.
///
/// Called from the status poll because that is already asking mpv where it is;
/// doing it again on its own timer would be the same question twice.
fn remember(
    state: &Rc<RefCell<ReleaseState>>,
    client: &Rc<Client>,
    window: &MainWindow,
    position: Duration,
    duration: Option<Duration>,
    ticks: &Cell<u32>,
) {
    const EVERY: u32 = 8;

    let episode = window.get_current_episode();
    if episode == 0 || position == Duration::ZERO {
        return;
    }

    let tick = ticks.get().wrapping_add(1);
    ticks.set(tick);
    if !tick.is_multiple_of(EVERY) {
        return;
    }

    let (release_id, source_id, finished) = {
        let state = state.borrow();
        let mut store = state.progress.borrow_mut();
        let finished = store.record(state.release_id, episode, position, duration);
        store.flush();
        (
            state.release_id,
            state.selected_source().map(|source| source.id),
            finished,
        )
    };

    if !finished {
        return;
    }
    tracing::info!(episode, "episode finished");

    // The account is told once, at the moment it becomes true. The API has no
    // endpoint for a position, so this is the whole of what can be synced.
    let (Some(source_id), true) = (source_id, client.is_authenticated()) else {
        return;
    };

    let api = (**client).clone();
    tasks::spawn(
        async move { api.mark_watched(release_id, source_id, episode).await },
        move |result| match result {
            Ok(()) => tracing::info!(episode, "marked watched on the account"),
            Err(error) => tracing::warn!(%error, episode, "could not mark the episode watched"),
        },
    );
}

// ---------------------------------------------------------------------------
// Formatting
// ---------------------------------------------------------------------------

fn fraction_of(position: Duration, duration: Option<Duration>) -> f32 {
    match duration {
        Some(total) if total.as_secs_f32() > 0.0 => {
            (position.as_secs_f32() / total.as_secs_f32()).clamp(0.0, 1.0)
        }
        _ => 0.0,
    }
}

/// Describes the picture: the source resolution, and what it is being
/// rendered at when that is larger.
///
/// A frame rate only when frames are being generated and the rate leaving
/// the filters shows it. Interpolation resamples timing without making
/// frames, so advertising a higher fps for it would be a claim the player
/// cannot back.
fn quality_label(
    source: Option<(u32, u32)>,
    filtered: Option<(u32, u32)>,
    rendered: Option<(u32, u32)>,
    generated_fps: Option<f64>,
    ru: bool,
) -> String {
    let Some((_, source_h)) = source else {
        return "—".to_owned();
    };

    // A network that enlarged the picture is named, so the step reads as
    // the network's and not the shaders'.
    let mut label = format!("{source_h}p");
    let mut top = source_h;
    if let Some((_, filtered_h)) = filtered
        && filtered_h > source_h
    {
        let ai = if ru { "ИИ" } else { "AI" };
        label = format!("{label} → {filtered_h}p {ai}");
        top = filtered_h;
    }
    if let Some((_, rendered_h)) = rendered
        && rendered_h > top
    {
        label = format!("{label} → {rendered_h}p");
    }
    match generated_fps {
        Some(fps) => format!("{label} · {fps:.0} fps"),
        None => label,
    }
}

/// The rate frame generation is producing, when it is on and working.
fn generated_fps(status: &anirust_player::Status, settings: &Settings) -> Option<f64> {
    settings.frame_rate.get().checked_sub(1)?;
    let source = status.source_fps?;
    let out = status.output_fps?;
    (out > source * 1.3).then_some(out)
}

/// Whether the filters are still producing what the menus asked for: the
/// generated frame rate and/or the doubled picture size.
fn filters_producing(
    status: &anirust_player::Status,
    settings: &Settings,
    enhancement: &Enhancement,
    generated: Option<f64>,
) -> Option<bool> {
    let (_, source_h) = status.video_size?;
    let upscale_fits = source_h <= settings.upscale_limit();
    let frames_work = enhancement.frames.is_none() || generated.is_some();
    let upscale_works = !enhancement.upscale
        || !upscale_fits
        || status
            .filtered_size
            .is_some_and(|(_, filtered_h)| filtered_h >= source_h * 3 / 2);
    Some(frames_work && upscale_works)
}

#[derive(Clone, Copy)]
struct RecoveryPoint {
    generation: u64,
    file_loads: u64,
    failures: u64,
    position: Duration,
}

/// Watches the neural filters throughout playback: judges, once, whether the
/// filters switched on are doing their work, and catches a processing failure
/// later in the episode as well.
///
/// mpv drops a failed filter and plays on, or ends the file with an error
/// when the picture pipeline itself fails. Either way the filters are turned
/// off and playback continues on the same stream: when mpv is still playing
/// that is all that is needed, and when the file was unloaded it is reopened
/// at the same rendition and position without enhancement.
fn check_filters(
    window: &MainWindow,
    app: &App,
    status: &anirust_player::Status,
    settings: &Settings,
    generated: Option<f64>,
    fresh: bool,
) {
    let enhancement = settings.enhancement();
    let generation = app.play_generation.get();
    let previous = settings
        .recovery
        .get()
        .filter(|point| point.generation == generation && point.file_loads == status.file_loads);
    if !fresh {
        // The idle snapshot can arrive one poll before mpv's error event.
        if !enhancement.is_empty()
            && !status.loaded
            && let Some(point) = previous
            && point.failures != status.load_failures
            && (app
                .playing
                .borrow()
                .as_ref()
                .is_some_and(|active| point.file_loads > active.file_loads_before)
                || app.local_playback.borrow().is_some())
            && app.torrent_start.borrow().is_none()
        {
            settings.recovery.set(None);
            let note = anirust_player::frames::last_error();
            fail_filters(
                window,
                app,
                status,
                settings,
                note.as_deref(),
                Some(point.position),
            );
        }
        return;
    }
    settings.recovery.set(Some(RecoveryPoint {
        generation,
        file_loads: status.file_loads,
        failures: status.load_failures,
        position: status
            .position
            .or_else(|| previous.map(|p| p.position))
            .unwrap_or_default(),
    }));
    if enhancement.is_empty() {
        return;
    }

    let Some(since) = settings.filters_since.get() else {
        if let Some(note) = anirust_player::frames::last_error() {
            fail_filters(window, app, status, settings, Some(&note), None);
            return;
        }
        // Confirmed filters that stop producing the frame rate or size they
        // were chosen for have been dropped by mpv. Require a few ticks while
        // playing, so a transient reconfigure or a stall is not mistaken for
        // a processing failure.
        if settings.filters_working.get() && status.loaded && status.state == PlaybackState::Playing
        {
            if filters_producing(status, settings, &enhancement, generated) != Some(false) {
                settings.filter_missing.set(0);
            } else {
                let missing = settings.filter_missing.get().saturating_add(1);
                settings.filter_missing.set(missing);
                if missing >= 4 {
                    fail_filters(window, app, status, settings, None, None);
                }
            }
        }
        return;
    };

    // mpv's figures trail a change: right after one they still speak of the
    // filters before.
    if since.elapsed() < Duration::from_secs(3) {
        return;
    }
    let Some((_, source_h)) = status.video_size else {
        return;
    };
    if filters_producing(status, settings, &enhancement, generated) == Some(true) {
        tracing::info!(?generated, "the neural filters are working");
        settings.filters_since.set(None);
        settings.filters_working.set(true);
        settings.filter_missing.set(0);
        if enhancement.upscale && source_h > settings.upscale_limit() {
            show_hint(
                window,
                upscale_too_tall(
                    source_h,
                    settings.upscale_limit(),
                    window.get_lang() == "ru",
                ),
            );
        }
        return;
    }

    let note = anirust_player::frames::last_error();
    // With no note the script raised nothing: the filter is there and has
    // not delivered. On vs-mlrt that is a TensorRT engine still building for
    // a new size or network — minutes, once — or a load the card cannot
    // carry, so it is given time before anything is said.
    let grace = if settings.on_mlrt() { 300 } else { 6 };
    if note.is_none() && since.elapsed() < Duration::from_secs(grace) {
        return;
    }
    fail_filters(window, app, status, settings, note.as_deref(), None);
}

/// Turns the neural filters off and reports why, optionally reopening the
/// same stream where it stopped when mpv unloaded it on the error.
fn fail_filters(
    window: &MainWindow,
    app: &App,
    status: &anirust_player::Status,
    settings: &Settings,
    note: Option<&str>,
    restart: Option<Duration>,
) {
    let player = app.bridge.player();
    let ru = window.get_lang() == "ru";
    let backend = settings.backend();
    let mlrt = settings.on_mlrt();
    tracing::warn!(
        note = note.unwrap_or("none"),
        ?restart,
        "the neural filters failed; disabling enhancement"
    );
    settings.disable_generation(window, player, &app.prefs);
    show_hint(window, filters_failed(note, backend, mlrt, ru));
    if let Some(position) = restart {
        restart_after_failure(app, settings, status, position);
    }
}

/// Continues the stream that failed in the same rendition and at the same
/// position, now without neural enhancement.
fn restart_after_failure(
    app: &App,
    settings: &Settings,
    status: &anirust_player::Status,
    position: Duration,
) {
    let local = app
        .local_playback
        .borrow()
        .as_ref()
        .map(|(path, _)| path.clone());
    let (source, torrent_url) = if let Some(path) = local {
        (MediaSource::new(path).start_at(position), None)
    } else {
        let mut playing = app.playing.borrow_mut();
        let Some(active) = playing.as_mut() else {
            return;
        };
        let quality = settings.quality.get();
        let Some(source) = active.source_at(quality, position) else {
            tracing::warn!(quality, "no rendition left to resume playback with");
            return;
        };
        let torrent_url = active.torrent.as_ref().map(|_| source.url.clone());
        // The reopened file replaces the one that failed: progress and
        // title ownership must point at the new load, as `start` sets them.
        active.opened = source.url.clone();
        active.file_loads_before = status.file_loads;
        (source, torrent_url)
    };

    if let Err(error) = app.bridge.play(source) {
        tracing::warn!(%error, "could not reopen the stream after a processing error");
        return;
    }
    if settings.seek_resume.get() {
        app.bridge
            .player()
            .later("resume after failed seek", |player| {
                player.set_paused(false)
            });
    }
    if let Some((_, loads)) = app.local_playback.borrow_mut().as_mut() {
        *loads = status.file_loads;
        settings.local_load_failures.set(status.load_failures);
    }
    if let Some(url) = torrent_url {
        *app.torrent_start.borrow_mut() = Some(TorrentStart {
            url,
            fallback: None,
            resume: (position > Duration::ZERO).then_some(position),
            history: None,
            file_loads: status.file_loads,
            load_failures: status.load_failures,
            opened_at: Instant::now(),
            applying_tracks: false,
            pause_after_load: false,
        });
    }
    settings.tracks_stale.set(true);
    settings.reset_sync();
    settings.seek_resume.set(false);
    settings.seek_since.set(None);
    settings.pause_wanted.set(None);
    settings.watch.borrow_mut().reset();
}

/// Why neural upscaling leaves this source alone.
fn upscale_too_tall(source_h: u32, limit: u32, ru: bool) -> String {
    if ru {
        format!("Нейросеть увеличивает видео до {limit}p; {source_h}p и так крупное")
    } else {
        format!("The network enlarges video up to {limit}p; {source_h}p is large already")
    }
}

/// The line on screen for filters that did not start: what is missing when
/// that is known, else the last line of the script's note — Python's own
/// summary of the error — else the likely reason for there being none.
fn filters_failed(note: Option<&str>, backend: Option<Backend>, mlrt: bool, ru: bool) -> String {
    if backend == Some(Backend::OpenVino)
        && let Some(missing) = gpus::missing_compute_runtime()
    {
        return missing.advice(ru).to_owned();
    }
    let reason = note
        .and_then(|note| note.lines().rev().find(|line| !line.trim().is_empty()))
        .map(|line| {
            let line = line.trim();
            match line.char_indices().nth(160) {
                Some((at, _)) => format!("{}…", &line[..at]),
                None => line.to_owned(),
            }
        });
    match (reason, ru) {
        (Some(reason), true) => format!("Нейросеть не запустилась: {reason}"),
        (Some(reason), false) => format!("The neural filters did not start: {reason}"),
        (None, true) if mlrt => {
            "Нейросеть не успевает за этим видео: уберите плавность или нейросетевое увеличение"
                .to_owned()
        }
        (None, false) if mlrt => {
            "The network cannot keep up with this video: turn off smoothness or the neural upscale"
                .to_owned()
        }
        (None, true) => {
            "Нейросеть не запустилась: нет VapourSynth или фильтра VapourSynth в libmpv".to_owned()
        }
        (None, false) => {
            "The neural filters did not start: no VapourSynth, or no VapourSynth filter in libmpv"
                .to_owned()
        }
    }
}

/// Says, once, that the engine is compiling a network for this card, when
/// the picture has stood still for a few seconds after the filters changed —
/// otherwise a frozen frame goes unexplained.
fn explain_engine_build(window: &MainWindow, settings: &Settings) {
    let Some(since) = settings.filters_since.get() else {
        return;
    };
    if !settings.on_mlrt()
        || settings.engine_build_said.get()
        || since.elapsed() < std::time::Duration::from_secs(3)
    {
        return;
    }
    settings.engine_build_said.set(true);
    let ru = window.get_lang() == "ru";
    show_hint(
        window,
        if ru {
            "Готовлю нейросеть под эту видеокарту: один раз для каждого размера кадра"
        } else {
            "Preparing the network for this GPU: once for each picture size"
        }
        .to_owned(),
    );
}

/// What the quality menu calls a rendition.
fn quality_name(height: u32) -> String {
    if height == anirust_extract::UNKNOWN_HEIGHT {
        "auto".to_owned()
    } else {
        format!("{height}p")
    }
}

/// Matches the names the Slint side compares against.
fn state_name(state: PlaybackState) -> &'static str {
    match state {
        PlaybackState::Idle => "idle",
        PlaybackState::Loading => "loading",
        PlaybackState::Buffering => "buffering",
        PlaybackState::Playing => "playing",
        PlaybackState::Paused => "paused",
        PlaybackState::Ended => "ended",
    }
}

/// `1x`, `1.5x` — no trailing zero on whole rates.
fn format_speed(speed: f64) -> String {
    if (speed.fract()).abs() < f64::EPSILON {
        format!("{speed:.0}x")
    } else {
        format!("{speed}x")
    }
}

/// Whether the system's language is Russian. Asked of the system itself:
/// `LANG` and the rest are set in a Unix terminal, but not on Windows, nor
/// for a program macOS starts from the Finder — there, they said English to
/// a Russian desktop.
fn system_is_russian() -> bool {
    sys_locale::get_locale().is_some_and(|locale| locale.to_ascii_lowercase().starts_with("ru"))
}

pub fn format_time(value: Duration) -> String {
    let total = value.as_secs();
    let (hours, minutes, seconds) = (total / 3600, (total % 3600) / 60, total % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

/// Where the log goes. A release build on Windows has no console, so its log
/// is a file in the data folder, `anirust.log`, started afresh each run —
/// something a tester can send. Everywhere else it is standard error.
fn log_writer() -> tracing_subscriber::fmt::writer::BoxMakeWriter {
    use tracing_subscriber::fmt::writer::BoxMakeWriter;

    if cfg!(all(windows, not(debug_assertions))) {
        let file = dirs::data_local_dir()
            .map(|dir| dir.join("anirust"))
            .and_then(|dir| {
                std::fs::create_dir_all(&dir).ok()?;
                std::fs::File::create(dir.join("anirust.log")).ok()
            });
        if let Some(file) = file {
            return BoxMakeWriter::new(std::sync::Mutex::new(file));
        }
    }
    BoxMakeWriter::new(std::io::stderr)
}

/// The API client. `ANIRUST_API_URL` points it elsewhere — another of the
/// service's hosts — for checking whether a behaviour is the host's.
fn api_client() -> anirust_api::Result<Client> {
    match std::env::var("ANIRUST_API_URL") {
        Ok(url) if !url.trim().is_empty() => Client::builder().base_urls([url.trim()]).build(),
        _ => Client::new(),
    }
}

/// The client pictures come through. Bounded in time: a picture from a host
/// the network blocks — YouTube's thumbnails, from some countries — would
/// otherwise hang its request for good.
fn reqwest_client() -> reqwest::Client {
    reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(5))
        .timeout(std::time::Duration::from_secs(20))
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// A release to open straight away, if one was named.
fn release_id_from_args() -> Result<Option<i64>> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.as_slice() {
        [] => Ok(None),
        [id] => id
            .parse()
            .map(Some)
            .context("the release id must be a number"),
        _ => bail!("usage: anirust [release-id]"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_processing_failure_clears_the_neural_menus_and_pending_check() {
        let kept = preferences::PlayerPreferences {
            frame_rate: adapt::RATE_SIXTY,
            neural_upscale: true,
            ..Default::default()
        };
        let settings = Settings::from_preferences(kept);
        assert!(!settings.enhancement().is_empty());
        settings.filters_since.set(Some(Instant::now()));
        settings.filters_working.set(true);
        settings.filter_missing.set(3);
        settings.engine_build_said.set(true);

        settings.clear_generation();

        assert_eq!(settings.frame_rate.get(), 0);
        assert!(!settings.neural_upscale.get());
        assert!(settings.enhancement().is_empty());
        assert!(settings.filters_since.get().is_none());
        assert!(!settings.filters_working.get());
        assert_eq!(settings.filter_missing.get(), 0);
        assert!(!settings.engine_build_said.get());
    }

    #[test]
    fn a_processing_fallback_resumes_the_same_rendition_at_the_same_position() {
        use std::collections::BTreeMap;

        use anirust_extract::{StreamKind, StreamVariant};

        let stream = ResolvedStream {
            variants: vec![
                StreamVariant {
                    height: 1080,
                    url: "https://cdn.example/1080.m3u8".into(),
                    kind: StreamKind::Hls,
                },
                StreamVariant {
                    height: 720,
                    url: "https://cdn.example/720.m3u8".into(),
                    kind: StreamKind::Hls,
                },
            ],
            headers: BTreeMap::from([
                ("Referer".to_owned(), "https://host/".to_owned()),
                ("User-Agent".to_owned(), "AniRust test".to_owned()),
            ]),
            ..ResolvedStream::default()
        };
        let active = ActiveStream {
            stream,
            source: "AniLibria".into(),
            torrent: None,
            opened: "https://cdn.example/720.m3u8".into(),
            file_loads_before: 0,
            episode: 1,
        };

        let resumed = active
            .source_at(1, Duration::from_secs(37))
            .expect("the selected rendition");
        assert_eq!(resumed.url, "https://cdn.example/720.m3u8");
        assert_eq!(resumed.start_at, Some(Duration::from_secs(37)));
        assert_eq!(
            resumed.headers.get("Referer").map(String::as_str),
            Some("https://host/")
        );
        assert_eq!(
            resumed.headers.get("User-Agent").map(String::as_str),
            Some("AniRust test")
        );
        assert!(!resumed.manual_tracks);

        let from_start = active.source_at(0, Duration::ZERO).unwrap();
        assert_eq!(from_start.url, "https://cdn.example/1080.m3u8");
        assert_eq!(from_start.start_at, None);
        // An index beyond the list still gives a rendition instead of
        // dropping playback.
        assert_eq!(
            active.source_at(9, Duration::from_secs(5)).unwrap().url,
            "https://cdn.example/1080.m3u8"
        );
    }

    #[test]
    fn a_status_from_the_previous_file_is_not_current() {
        let status = |loaded: bool, path: Option<&str>, file_loads: u64| Status {
            loaded,
            path: path.map(str::to_owned),
            file_loads,
            ..Status::default()
        };
        assert!(!status_is_current(
            &status(true, Some("http://old"), 4),
            "http://new",
            4
        ));
        // Reopening the same URL has not loaded this playback until the
        // completed-load counter moves past where it started.
        assert!(!status_is_current(
            &status(true, Some("http://new"), 4),
            "http://new",
            4
        ));
        assert!(!status_is_current(
            &status(false, Some("http://new"), 5),
            "http://new",
            4
        ));
        assert!(status_is_current(
            &status(true, Some("http://new"), 5),
            "http://new",
            4
        ));
        // mpv may normalize a Windows file path's separators.
        assert!(status_is_current(
            &status(true, Some(r"C:\shows\ep.mkv"), 5),
            "C:/shows/ep.mkv",
            4
        ));
    }

    #[test]
    fn an_engine_update_key_separates_engines_and_versions() {
        assert_eq!(
            engine_update_key(Backend::TensorRt, "1.6.1.120"),
            engine_update_key(Backend::TensorRt, "1.6.1.120")
        );
        assert_ne!(
            engine_update_key(Backend::TensorRt, "1.6.1.120"),
            engine_update_key(Backend::TensorRt, "1.6.1.121")
        );
        assert_ne!(
            engine_update_key(Backend::TensorRt, "10.2"),
            engine_update_key(Backend::MigraphX, "10.2")
        );
    }

    #[test]
    fn a_failed_filter_is_explained_by_the_last_line_of_its_note() {
        let note = "Traceback (most recent call last):\n  File \"rife.vpy\", line 40\n\
                    vapoursynth.Error: no GPU device\n\n";
        assert_eq!(
            filters_failed(Some(note), None, false, false),
            "The neural filters did not start: vapoursynth.Error: no GPU device"
        );
        // A long one is cut, on a character, not a byte.
        let long = "ж".repeat(300);
        let line = filters_failed(Some(&long), None, false, true);
        assert!(line.ends_with('…'));
        assert!(line.chars().count() < 200, "{line}");
        // No note at all: the filter itself is missing, most likely.
        assert!(filters_failed(None, None, false, true).contains("VapourSynth"));
        assert!(filters_failed(None, None, true, true).contains("не успевает"));
    }

    #[test]
    fn engines_are_offered_for_the_gpus_the_machine_has() {
        let all = [true; 3];
        // NVIDIA alone: TensorRT, not OpenVINO or MIGraphX.
        assert_eq!(offered_engines(all, Some(&[0x10de])), [true, false, false]);
        // A laptop with Intel graphics and an NVIDIA card: both.
        assert_eq!(
            offered_engines(all, Some(&[0x8086, 0x10de])),
            [true, true, false]
        );
        // Windows' software renderer counts for nothing.
        assert_eq!(
            offered_engines(all, Some(&[0x1414, 0x1002])),
            [false, false, true]
        );
        // Only what this build carries, GPU or not.
        assert_eq!(
            offered_engines([true, true, false], Some(&[0x1002])),
            [false; 3]
        );
        // GPUs unknown: everything carried.
        assert_eq!(
            offered_engines([true, true, false], None),
            [true, true, false]
        );
    }

    #[test]
    fn the_recommended_engine_prefers_the_discrete_card() {
        let tensorrt = backend_index(Backend::TensorRt) + 1;
        let openvino = backend_index(Backend::OpenVino) + 1;
        let migraphx = backend_index(Backend::MigraphX) + 1;
        let offered = [true; 3];
        assert_eq!(
            recommended_engine(Some(&[0x8086, 0x1002, 0x10de]), &offered),
            tensorrt
        );
        assert_eq!(
            recommended_engine(Some(&[0x8086, 0x1002]), &offered),
            migraphx
        );
        assert_eq!(recommended_engine(Some(&[0x8086]), &offered), openvino);
        assert_eq!(recommended_engine(Some(&[0x106b]), &offered), 0);
        assert_eq!(recommended_engine(None, &offered), 0);
        assert_eq!(
            recommended_engine(Some(&[0x8086, 0x10de]), &[false, true, false]),
            openvino
        );
    }

    #[test]
    fn a_kept_engine_the_menu_no_longer_offers_falls_back_to_vulkan() {
        assert_eq!(engine_kept(1, &[true, true, false]), 1);
        assert_eq!(engine_kept(3, &[true, true, false]), 0);
        assert_eq!(engine_kept(9, &[true, true, true]), 0);
        assert_eq!(engine_kept(0, &[false, false, false]), 0);
    }

    #[test]
    fn a_delay_reads_with_its_sign_and_the_locale_decimal() {
        assert_eq!(format_delay(0.0, true), "0");
        assert_eq!(format_delay(0.3, false), "+0.3");
        assert_eq!(format_delay(-1.2, true), "−1,2");
        assert_eq!(format_delay(0.04, false), "0");
    }

    #[test]
    fn ten_steps_up_and_ten_down_come_back_to_none() {
        let mut delay = 0.0;
        for _ in 0..10 {
            delay = step_delay(delay, 1);
        }
        assert!((delay - 1.0).abs() < 1e-9, "{delay}");
        for _ in 0..10 {
            delay = step_delay(delay, -1);
        }
        assert_eq!(format_delay(delay, false), "0");
        assert_eq!(step_delay(2.7, 0), 0.0);
    }

    #[test]
    fn upscaling_is_reported_as_a_transformation() {
        assert_eq!(
            quality_label(Some((1280, 720)), None, Some((2560, 1440)), None, true),
            "720p → 1440p"
        );
    }

    #[test]
    fn rendering_at_the_source_size_reports_one_number() {
        assert_eq!(
            quality_label(Some((1280, 720)), None, Some((1280, 720)), None, true),
            "720p"
        );
    }

    #[test]
    fn a_smaller_render_never_reads_as_an_upgrade() {
        assert_eq!(
            quality_label(Some((1920, 1080)), None, Some((1280, 720)), None, true),
            "1080p"
        );
    }

    #[test]
    fn generated_frames_add_their_rate() {
        assert_eq!(
            quality_label(
                Some((1280, 720)),
                None,
                Some((2560, 1440)),
                Some(59.94),
                true
            ),
            "720p → 1440p · 60 fps"
        );
    }

    #[test]
    fn a_network_upscale_is_named_on_its_step() {
        assert_eq!(
            quality_label(
                Some((1280, 720)),
                Some((2560, 1440)),
                Some((3840, 2160)),
                None,
                true
            ),
            "720p → 1440p ИИ → 2160p"
        );
        // Frame generation brought the picture down: not an upscale.
        assert_eq!(
            quality_label(
                Some((1920, 1080)),
                Some((1280, 720)),
                Some((3840, 2160)),
                Some(60.0),
                true
            ),
            "1080p → 2160p · 60 fps"
        );
    }

    #[test]
    fn nothing_loaded_shows_a_placeholder() {
        assert_eq!(quality_label(None, None, None, None, true), "—");
    }

    #[test]
    fn an_unlabelled_rendition_is_called_auto() {
        assert_eq!(quality_name(anirust_extract::UNKNOWN_HEIGHT), "auto");
        assert_eq!(quality_name(1080), "1080p");
    }

    #[test]
    fn whole_speeds_lose_the_decimal() {
        assert_eq!(format_speed(1.0), "1x");
        assert_eq!(format_speed(2.0), "2x");
        assert_eq!(format_speed(1.5), "1.5x");
    }

    #[test]
    fn times_gain_an_hour_field_only_when_needed() {
        assert_eq!(format_time(Duration::from_secs(62)), "1:02");
        assert_eq!(format_time(Duration::from_secs(3_723)), "1:02:03");
    }

    #[test]
    fn progress_is_bounded_and_safe_without_a_duration() {
        assert_eq!(
            fraction_of(Duration::from_secs(30), Some(Duration::from_secs(60))),
            0.5
        );
        assert_eq!(
            fraction_of(Duration::from_secs(90), Some(Duration::from_secs(60))),
            1.0
        );
        assert_eq!(fraction_of(Duration::from_secs(30), None), 0.0);
    }
}
