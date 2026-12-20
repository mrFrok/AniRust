// SPDX-License-Identifier: GPL-3.0-or-later

//! Signing in, and keeping the session between runs.
//!
//! The token goes to the platform's secret store — Secret Service, Keychain,
//! Credential Manager — rather than to a file beside the config. It is a bearer
//! credential: anything holding it is the account, for as long as the account
//! lets it be.
//!
//! A machine with no secret store running (a headless Linux box, a session
//! without a keyring daemon) is not an error worth refusing to start over. The
//! session then lasts until the client is closed, and the viewer is told as
//! much by being asked to sign in again next time.

use std::cell::RefCell;
use std::rc::Rc;

use slint::ComponentHandle;

use anirust_api::{Client, Profile, ProfileToken, Release, SignInError};
use slint::{Model, VecModel};

use crate::{Account, AccountSettings, HistoryItem, MainWindow, PersonItem, tasks};

/// What the secret store files this under.
const SERVICE: &str = "dev.anirust.client";
/// One account per installation for now, so the entry has a fixed name rather
/// than the login — which is not known until after it is needed.
const ENTRY: &str = "anixart-token";

/// Who is signed in.
#[derive(Default)]
pub struct Session {
    pub login: String,
    pub id: i64,
    pub authenticated: bool,
    /// The releases behind the profile screen's recent list, so clicking one
    /// opens the release it stands for.
    pub recent: Vec<Release>,
}

impl Session {
    /// The release one row of the recent list stands for.
    #[must_use]
    pub fn recent_at(&self, index: usize) -> Option<&Release> {
        self.recent.get(index)
    }
}

/// How many of the account's last releases the profile screen shows.
///
/// Enough to answer "where was I" and short enough that the screen is still
/// about the account rather than about the history, which has a tab of its own.
const RECENT: usize = 5;

/// Restores a saved session, if the secret store has one.
///
/// Only sets the token: whether it is still valid is answered by the first
/// request that uses it, and asking up front would delay the screen for a
/// question nothing is waiting on.
pub fn restore(
    window: &MainWindow,
    session: &Rc<RefCell<Session>>,
    client: &Client,
    http: reqwest::Client,
) {
    let Some((id, token)) = stored_session() else {
        return;
    };

    client.set_token(Some(token));
    {
        let mut session = session.borrow_mut();
        session.authenticated = true;
        session.id = id;
    }
    window.set_signed_in(true);

    // The name is worth a request: the header says who is signed in, and a
    // token alone does not say.
    let weak = window.as_weak();
    let session = Rc::clone(session);
    tasks::spawn_session(
        client,
        |mine| async move { mine.profile(id).await },
        move |profile| {
            let Some(window) = weak.upgrade() else { return };
            match profile {
                Ok(profile) => {
                    session.borrow_mut().login = profile.login.clone();
                    show_profile(&window, &profile, http);
                }
                Err(anirust_api::Error::Status {
                    status: reqwest::StatusCode::UNAUTHORIZED,
                }) => {
                    window.invoke_sign_out();
                }
                Err(error) => tracing::warn!(%error, "the saved profile could not be loaded"),
            }
        },
    );
}

/// Fetches the account's profile again and puts it on screen.
///
/// Called on arriving at the profile. Every count on it moves the moment a
/// release changes list or an episode is ticked, and the profile fetched at
/// sign-in would go on showing the numbers from then. A failure leaves the
/// last numbers up: stale counts are better than none, and a token that has
/// actually expired is found out by the next request that needs it.
pub fn refresh_profile(
    window: &MainWindow,
    session: &Rc<RefCell<Session>>,
    people: &Rc<RefCell<crate::people::PeopleState>>,
    client: &Client,
    http: reqwest::Client,
) {
    let id = {
        let session = session.borrow();
        if !session.authenticated || session.id <= 0 {
            return;
        }
        session.id
    };
    let weak = window.as_weak();
    let people = Rc::clone(people);
    tasks::spawn_session(
        client,
        |api| async move { api.profile(id).await },
        move |profile| {
            let Some(window) = weak.upgrade() else { return };
            match profile {
                // Only if the account's own profile is still the one wanted: the
                // viewer may have opened someone else's while this was out.
                Ok(profile) if window.get_profile_is_mine() => {
                    show_profile(&window, &profile, http.clone());
                    crate::people::show_friends(
                        &window,
                        &people,
                        profile.friends_preview.clone(),
                        &http,
                    );
                }
                Ok(_) => {}
                Err(error) => tracing::debug!(%error, "the profile could not be refreshed"),
            }
        },
    );
}

/// Takes a release out of the account's history, from the profile's list of
/// what was watched lately, and fetches that list again.
///
/// The row goes at once and comes back if the server refuses. Fetching again
/// afterwards rather than trusting the removal: the history is the server's
/// list, and the next one along should move up into the place left.
pub fn remove_recent(
    window: &MainWindow,
    session: &Rc<RefCell<Session>>,
    client: Rc<Client>,
    http: reqwest::Client,
    index: usize,
) {
    let Some(release_id) = session.borrow().recent_at(index).map(|release| release.id) else {
        return;
    };

    // Off the screen now; the fetch below puts the true list up.
    let model = window.get_recent();
    if let Some(rows) = model.as_any().downcast_ref::<VecModel<HistoryItem>>()
        && index < rows.row_count()
    {
        rows.remove(index);
    }
    session.borrow_mut().recent.remove(index);

    let weak = window.as_weak();
    let session = Rc::clone(session);
    tasks::spawn_session(
        &Rc::clone(&client),
        |api| async move { api.history_delete(release_id).await },
        move |result| {
            let Some(window) = weak.upgrade() else { return };
            if let Err(error) = &result {
                tracing::warn!(%error, release_id, "the release was not removed from the history");
            }
            // Either way the list is fetched again: removed, it closes the gap;
            // refused, it brings the row back.
            load_recent(&window, &session, client, http);
        },
    );
}

/// Signs in and, if that works, remembers the token.
pub fn sign_in(
    window: &MainWindow,
    session: &Rc<RefCell<Session>>,
    client: Rc<Client>,
    http: reqwest::Client,
    login: String,
    password: String,
) {
    if login.is_empty() || password.is_empty() {
        return;
    }

    window.set_sign_in_busy(true);
    window.set_sign_in_error("".into());

    let weak = window.as_weak();
    let session = Rc::clone(session);
    let owner = client.for_session();
    tasks::spawn_session(
        &owner,
        |api| async move {
            let result = api.sign_in(&login, &password).await;
            (result, login)
        },
        move |(result, login)| {
            let Some(window) = weak.upgrade() else { return };
            window.set_sign_in_busy(false);

            match result {
                Ok((profile, token)) => {
                    signed_in(&window, &session, &client, http, profile, &token, login);
                }
                Err(error) => {
                    tracing::info!(%error, "sign-in refused");
                    window.set_sign_in_error(reason(&error).into());
                }
            }
        },
    );
}

/// Takes up a session the service has just handed over — by signing in, by
/// finishing registration, or by setting a forgotten password anew.
pub fn signed_in(
    window: &MainWindow,
    session: &Rc<RefCell<Session>>,
    client: &Client,
    http: reqwest::Client,
    mut profile: Profile,
    token: &ProfileToken,
    login: String,
) {
    if profile.id <= 0 || token.token.trim().is_empty() {
        window.set_sign_in_error("start-over".into());
        return;
    }
    client.set_token(Some(token.token.clone()));
    // The token's own id is not the account's: the profile's is.
    let id = profile.id;
    remember(id, &token.token);

    // The answer carries the profile, so the screen is complete before it is
    // first looked at.
    if profile.login.is_empty() {
        profile.login = login;
    }
    let name = profile.login.clone();

    show_profile(window, &profile, http);
    window.set_sign_in_busy(false);
    window.set_signed_in(true);
    crate::notifications::refresh_count(window, client);
    window.invoke_refresh_bulletins(true);
    window.set_show_sign_in(false);
    window.set_password("".into());

    let mut session = session.borrow_mut();
    session.login = name;
    session.id = id;
    session.authenticated = true;
}

/// Ends the session, here and in the store.
pub fn sign_out(window: &MainWindow, session: &Rc<RefCell<Session>>, client: &Client) {
    client.set_token(None);
    forget();

    *session.borrow_mut() = Session::default();
    window.set_signed_in(false);
    window.invoke_refresh_bulletins(true);
    window.set_sign_in_busy(false);
    window.set_account_name("".into());
    window.set_account(Account::default());
    window.set_avatar_loaded(false);
    window.set_recent(slint::ModelRc::new(VecModel::<HistoryItem>::default()));
    window.set_unseen(0);
    window.set_notifications_open(false);
    // What the account's own screens were left holding: another account's
    // settings, people and half-done changes must not meet the next one.
    window.set_account_settings(AccountSettings::default());
    window.set_friend_requests(slint::ModelRc::new(VecModel::<PersonItem>::default()));
    window.set_settings_busy(false);
    window.set_settings_loading(false);
    window.set_settings_open(false);
    window.set_settings_login_suggestions(Default::default());
    window.set_email_code_pending(false);
    window.set_profile_is_mine(true);
    window.set_profile_friends(Default::default());
    window.set_notify_switches(Default::default());
    window.set_notification_items(Default::default());
    window.set_notifications_loading(false);
    window.set_notifications_has_more(false);
    window.set_notification_kind(0);
}

/// Loads what the account watched lately, for the profile screen.
///
/// Called when that screen is opened rather than at sign-in: it goes stale the
/// moment an episode is watched, and the screen is the only thing that shows
/// it.
pub fn load_recent(
    window: &MainWindow,
    session: &Rc<RefCell<Session>>,
    client: Rc<Client>,
    http: reqwest::Client,
) {
    if !session.borrow().authenticated {
        return;
    }

    let weak = window.as_weak();
    let session = Rc::clone(session);
    tasks::spawn_session(
        &client,
        |api| async move { api.history(0).await },
        move |page| {
            let Some(window) = weak.upgrade() else { return };
            let Ok(page) = page else {
                tracing::debug!("the history could not be loaded");
                return;
            };

            let releases: Vec<Release> = page.content.into_iter().take(RECENT).collect();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |since| since.as_secs() as i64);

            let items: Vec<HistoryItem> = releases
                .iter()
                .map(|release| HistoryItem {
                    title: release.title().into(),
                    episode: release
                        .last_view_episode
                        .as_ref()
                        .map_or(0, |episode| episode.position),
                    poster: slint::Image::default(),
                    poster_loaded: false,
                    minutes_ago: minutes_since(release.last_view_timestamp, now),
                })
                .collect();

            let model = Rc::new(VecModel::from(items));
            window.set_recent(slint::ModelRc::from(Rc::clone(&model)));

            let posters: Vec<String> = releases.iter().map(Release::poster_url).collect();
            session.borrow_mut().recent = releases;

            for (index, url) in posters.into_iter().enumerate() {
                let model = Rc::clone(&model);
                tasks::spawn(tasks::fetch_image(http.clone(), url), move |result| {
                    let Ok(buffer) = result else { return };
                    let Some(mut item) = model.row_data(index) else {
                        return;
                    };
                    item.poster = slint::Image::from_rgba8(buffer);
                    item.poster_loaded = true;
                    model.set_row_data(index, item);
                });
            }
        },
    );
}

/// How long ago something happened, in minutes, never negative.
///
/// A server clock a little ahead of this one would otherwise be reported as
/// the future, which reads as a bug rather than as the half-second it is.
pub(crate) fn minutes_since(then: i64, now: i64) -> i32 {
    if then <= 0 {
        return 0;
    }
    let minutes = (now - then).max(0) / 60;
    i32::try_from(minutes).unwrap_or(i32::MAX)
}

/// Puts the account's own profile on the screen: its name in the toolbar
/// as well as everything on the profile page.
fn show_profile(window: &MainWindow, profile: &Profile, http: reqwest::Client) {
    window.set_account_name(profile.login.as_str().into());
    show_account(window, profile, http);
}

/// Puts a profile on the profile page, picture and all — the account's own
/// or anyone else's. The toolbar is not touched: it names who is signed in.
pub(crate) fn show_account(window: &MainWindow, profile: &Profile, http: reqwest::Client) {
    window.set_account(Account {
        login: profile.login.as_str().into(),
        status: profile.status.as_str().into(),
        registered: date(profile.register_date).unwrap_or_default().into(),
        verified: profile.is_verified,
        watching: count(profile.watching_count),
        planned: count(profile.plan_count),
        watched: count(profile.completed_count),
        hold: count(profile.hold_on_count),
        dropped: count(profile.dropped_count),
        votes: count(profile.rate_count),
        comments: count(profile.comment_count),
        collections: count(profile.collection_count),
        friends: count(profile.friend_count),
        episodes_watched: count(profile.watched_episode_count),
        minutes_watched: count(profile.watched_time),
        genres: shares(&profile.preferred_genres).into(),
        audiences: shares(&profile.preferred_audiences).into(),
        themes: shares(&profile.preferred_themes).into(),
        dynamics: ints(last_days(&profile.watch_dynamics).map(|day| count(day.count))),
        dynamics_days: ints(last_days(&profile.watch_dynamics).map(|day| day.day)),
        stats_hidden: profile.is_stats_hidden,
        friend_status: match profile.friend_status {
            None => -1,
            Some(anirust_api::FriendStatus::RequestSent) => 0,
            Some(anirust_api::FriendStatus::RequestReceived) => 1,
            Some(anirust_api::FriendStatus::Friends) => 2,
        },
        blocked: profile.is_blocked,
        friend_requests_closed: profile.is_friend_requests_disallowed,
        online: profile.is_online,
    });

    // The account's own picture. The field is a URL where it has been seen at
    // all; if it ever turns out to be a storage id, as the poster field is,
    // this is the line that says so — building a URL from a guess at the host
    // would be inventing the protocol instead of reading it.
    window.set_avatar_loaded(false);
    let avatar = profile.avatar.clone();
    if !avatar.is_empty() && !avatar.starts_with("http") {
        tracing::warn!(%avatar, "the avatar is not a URL; the picture cannot be fetched");
        return;
    }
    // The page may show somebody else, or nobody, by the time the picture is
    // back: a late answer would put this person's face on the next page.
    let login = profile.login.clone();
    tasks::fetch_into(window, http, avatar, move |window, image| {
        if !same_page(window.get_account().login.as_str(), &login) {
            return;
        }
        window.set_avatar(image);
        window.set_avatar_loaded(true);
    });
}

/// Whether a picture that has just arrived still belongs on the page: the name
/// shown there is the one it was fetched for. A page whose name the server left
/// out has nothing to compare, and takes the picture it asked for.
fn same_page(shown: &str, wanted: &str) -> bool {
    wanted.is_empty() || shown == wanted
}

/// How many days of viewing the chart shows: the official client shows a
/// week and a day, and so does this.
const CHART_DAYS: usize = 8;

/// The last [`CHART_DAYS`] days of an account's viewing, oldest first.
fn last_days(days: &[anirust_api::WatchDay]) -> impl Iterator<Item = &anirust_api::WatchDay> {
    let mut sorted: Vec<&anirust_api::WatchDay> = days.iter().collect();
    sorted.sort_by_key(|day| day.timestamp);
    let skip = sorted.len().saturating_sub(CHART_DAYS);
    sorted.into_iter().skip(skip)
}

fn ints(values: impl Iterator<Item = i32>) -> slint::ModelRc<i32> {
    slint::ModelRc::new(VecModel::from(values.collect::<Vec<_>>()))
}

/// Shares as one line: "комедия 12%, фэнтези 10%, экшен 9%". The first
/// three, which is what fits beside a label and what the official client
/// shows.
fn shares(list: &[anirust_api::Share]) -> String {
    list.iter()
        .take(3)
        .map(|share| format!("{} {}%", share.name, share.percentage))
        .collect::<Vec<_>>()
        .join(", ")
}

/// A count as the interface carries it.
///
/// Slint has no 64-bit integer. Nobody has watched two billion of anything, so
/// the saturating cast is a formality — but a silent wrap would not be.
fn count(value: i64) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

/// The calendar date of a moment, as `2019-05-12`.
///
/// UTC rather than local time. This is a registration date shown to the day,
/// and a client that names a different day depending on which side of midnight
/// the machine sits would be claiming a precision it does not have.
///
/// Nothing is added to the dependency list for it: the arithmetic below is the
/// standard civil-from-days conversion, and it is four lines longer than the
/// import would have been.
pub(crate) fn date(seconds: i64) -> Option<String> {
    if seconds <= 0 {
        return None;
    }

    let days = seconds.div_euclid(86_400) + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let day_of_era = days - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let shifted_month = (5 * day_of_year + 2) / 153;

    let day = day_of_year - (153 * shifted_month + 2) / 5 + 1;
    let month = if shifted_month < 10 {
        shifted_month + 3
    } else {
        shifted_month - 9
    };
    let year = year_of_era + era * 400 + i64::from(month <= 2);

    Some(format!("{year:04}-{month:02}-{day:02}"))
}

/// Which message the sign-in form shows.
///
/// Named rather than spelled out: the strings live in the translations, and
/// this is the one place that knows which of them applies.
fn reason(error: &SignInError) -> &'static str {
    match error {
        SignInError::UnknownLogin => "unknown-login",
        SignInError::WrongPassword => "wrong-password",
        SignInError::Api(_) => "failed",
    }
}

// ---------------------------------------------------------------------------
// The secret store
// ---------------------------------------------------------------------------

fn entry() -> Option<keyring::Entry> {
    match keyring::Entry::new(SERVICE, ENTRY) {
        Ok(entry) => Some(entry),
        Err(error) => {
            tracing::info!(%error, "no secret store; the session will not outlive this run");
            None
        }
    }
}

/// The saved account id and token.
///
/// Stored as one secret with the id in front of it: the account's own name
/// comes from `profile/{id}`, so a token on its own would restore a session
/// that could not say whose it is.
fn stored_session() -> Option<(i64, String)> {
    let secret = match entry()?.get_password() {
        Ok(secret) if !secret.is_empty() => secret,
        Ok(_) | Err(keyring::Error::NoEntry) => return None,
        Err(error) => {
            tracing::info!(%error, "could not read the saved session");
            return None;
        }
    };

    // Sessions saved before the fix held the token's own id where the
    // account's belonged, and opened somebody else's profile as the
    // account's. They carry no version mark, and are dropped: signing in
    // once more is the only way to learn the account's id.
    let Some(current) = secret.strip_prefix(SESSION_FORMAT) else {
        tracing::info!("a saved session from an older version was dropped; sign in again");
        forget();
        return None;
    };
    let (id, token) = current.split_once(':')?;
    let id = id.parse().ok()?;
    (id > 0 && !token.trim().is_empty()).then(|| (id, token.to_owned()))
}

/// Marks a saved session as holding the account's id.
const SESSION_FORMAT: &str = "2:";

pub(crate) fn remember(id: i64, token: &str) {
    // A token without an account, or a blank one, is not a session: written to
    // the store it would outlive the run that wrote it and restore as nobody.
    if id <= 0 || token.trim().is_empty() {
        return;
    }
    let Some(entry) = entry() else { return };
    if let Err(error) = entry.set_password(&format!("{SESSION_FORMAT}{id}:{token}")) {
        tracing::warn!(%error, "could not save the session; it ends with this run");
    }
}

fn forget() {
    let Some(entry) = entry() else { return };
    match entry.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => {}
        Err(error) => tracing::warn!(%error, "could not clear the saved session"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_epoch_and_a_known_date() {
        assert_eq!(date(1), Some("1970-01-01".to_owned()));
        assert_eq!(date(1_557_662_400), Some("2019-05-12".to_owned()));
    }

    #[test]
    fn a_leap_day_is_a_day_of_its_own() {
        assert_eq!(date(1_582_934_400), Some("2020-02-29".to_owned()));
        assert_eq!(date(1_583_020_800), Some("2020-03-01".to_owned()));
    }

    #[test]
    fn a_century_that_is_not_a_leap_year() {
        // 1900 was not one, 2000 was: the rule the naive version gets wrong.
        assert_eq!(date(951_782_400), Some("2000-02-29".to_owned()));
    }

    #[test]
    fn an_account_with_no_date_has_none_to_show() {
        assert_eq!(date(0), None);
        assert_eq!(date(-1), None);
    }

    #[test]
    fn a_moment_in_the_future_is_not_reported_as_one() {
        assert_eq!(minutes_since(1_000, 940), 0);
        assert_eq!(minutes_since(1_000, 1_600), 10);
        assert_eq!(minutes_since(0, 1_600), 0);
    }

    #[test]
    fn the_chart_is_the_last_days_in_order() {
        let day = |ts: i64, d: i32| anirust_api::WatchDay {
            day: d,
            count: 1,
            timestamp: ts,
        };
        let days: Vec<_> = (0..12)
            .rev()
            .map(|n| day(n * 86_400, i32::try_from(n).unwrap_or(0) + 1))
            .collect();
        let shown: Vec<i32> = last_days(&days).map(|d| d.day).collect();
        assert_eq!(shown, [5, 6, 7, 8, 9, 10, 11, 12]);
    }

    #[test]
    fn shares_read_as_one_line_of_three() {
        let share = |n: &str, p: i32| anirust_api::Share {
            name: n.into(),
            percentage: p,
        };
        let list = [
            share("комедия", 12),
            share("фэнтези", 10),
            share("экшен", 9),
            share("драма", 2),
        ];
        assert_eq!(shares(&list), "комедия 12%, фэнтези 10%, экшен 9%");
    }

    #[test]
    fn a_count_too_large_for_the_interface_stops_at_the_top() {
        assert_eq!(count(12), 12);
        assert_eq!(count(i64::from(i32::MAX) + 1), i32::MAX);
    }

    #[test]
    fn a_picture_that_arrives_late_goes_to_the_page_it_was_fetched_for() {
        assert!(same_page("someone", "someone"));
        // The viewer opened somebody else, or signed out with nobody left.
        assert!(!same_page("next", "someone"));
        assert!(!same_page("", "someone"));
        // Nothing to compare against: the page takes the picture it asked for.
        assert!(same_page("", ""));
    }
}
