// SPDX-License-Identifier: GPL-3.0-or-later

//! The feed: posts from channels.
//!
//! Its own module rather than another destination in `home`, because nothing
//! about it is a grid of releases — the posts carry text, a picture and a
//! channel that can be followed, and following one changes every post from
//! it at once.

use std::cell::RefCell;
use std::rc::Rc;

use slint::{ComponentHandle, Model, VecModel};

use anirust_api::{Article, Channel, Client, CommentVote, Page};

use crate::{ChannelItem, FeedPost, MainWindow, tasks};

/// Which of the two feeds is up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Tab {
    /// The channels the account follows.
    #[default]
    Mine,
    /// The newest posts from every channel.
    Latest,
    /// Channels rather than posts: those followed, and suggestions.
    Channels,
}

impl Tab {
    #[must_use]
    pub fn at(index: i32) -> Self {
        match index {
            1 => Self::Latest,
            2 => Self::Channels,
            _ => Self::Mine,
        }
    }

    fn index(self) -> i32 {
        match self {
            Self::Mine => 0,
            Self::Latest => 1,
            Self::Channels => 2,
        }
    }
}

/// What the feed screen is showing, and what it was built from.
#[derive(Default)]
pub struct FeedState {
    tab: Tab,
    /// Bumped on every fetch, so a slow answer to an old question cannot
    /// overwrite the answer to a newer one.
    generation: u64,
    articles: Vec<Article>,
    posts: Option<Rc<VecModel<FeedPost>>>,
    /// The channels tab: subscriptions first, then suggestions.
    channels: Vec<Channel>,
    channel_items: Option<Rc<VecModel<ChannelItem>>>,
    /// A channel's own page, when one is open over the tabs.
    open_channel: Option<Channel>,
    /// Who is signed in, to know the account's own posts.
    account: Rc<RefCell<crate::session::Session>>,
}

impl FeedState {
    #[must_use]
    pub fn new(account: Rc<RefCell<crate::session::Session>>) -> Self {
        Self {
            account,
            ..Self::default()
        }
    }

    fn me(&self) -> i64 {
        self.account.borrow().id
    }

    fn next_generation(&mut self) -> u64 {
        self.generation += 1;
        self.generation
    }
}

pub fn reset(window: &MainWindow, state: &RefCell<FeedState>) {
    let mut feed = state.borrow_mut();
    *feed = FeedState {
        generation: feed.next_generation(),
        ..FeedState::new(Rc::clone(&feed.account))
    };
    drop(feed);
    window.set_feed_tab(Tab::default().index());
    window.set_feed_notice("".into());
    window.set_feed_loading(false);
    window.set_feed_can_write(false);
    window.set_channel_open(false);
    window.set_open_channel_item(Default::default());
    window.set_posts(Default::default());
    window.set_feed_channels(Default::default());
    window.set_subscription_count(0);
}

/// Loads the tab that is up. Called on arriving at the feed and on switching
/// tabs; without an account there is nothing to load, and the screen says so
/// on its own.
pub fn open(
    window: &MainWindow,
    state: &Rc<RefCell<FeedState>>,
    client: &Client,
    http: reqwest::Client,
    signed_in: bool,
) {
    // A tab is never drawn under a channel's page.
    let (tab, generation) = {
        let mut state = state.borrow_mut();
        state.open_channel = None;
        (state.tab, state.next_generation())
    };
    window.set_channel_open(false);
    window.set_feed_tab(tab.index());
    window.set_feed_notice("".into());

    if !signed_in {
        window.set_posts(slint::ModelRc::new(VecModel::<FeedPost>::default()));
        return;
    }

    if tab == Tab::Channels {
        load_channels(window, state, client, http, generation);
        return;
    }

    window.set_feed_loading(true);
    let weak = window.as_weak();
    let state = Rc::clone(state);
    tasks::spawn_session(
        client,
        |api| async move {
            match tab {
                Tab::Mine => api.feed(0).await,
                Tab::Latest | Tab::Channels => api.feed_latest(0).await,
            }
        },
        move |page: anirust_api::Result<Page<Article>>| {
            let Some(window) = weak.upgrade() else { return };
            if state.borrow().generation != generation {
                return;
            }
            window.set_feed_loading(false);
            match page {
                Ok(page) => show(&window, &state, page.content, generation, http),
                Err(error) => {
                    tracing::warn!(%error, ?tab, "the feed could not be loaded");
                    window.set_feed_notice(error.to_string().into());
                }
            }
        },
    );
}

// ---------------------------------------------------------------------------
// Channels
// ---------------------------------------------------------------------------

/// Loads the channels tab: the account's subscriptions, then suggestions it
/// does not follow yet.
fn load_channels(
    window: &MainWindow,
    state: &Rc<RefCell<FeedState>>,
    client: &Client,
    http: reqwest::Client,
    generation: u64,
) {
    window.set_feed_loading(true);
    let weak = window.as_weak();
    let state = Rc::clone(state);
    tasks::spawn_session(
        client,
        |api| async move {
            let mine = api
                .subscriptions(0, 1)
                .await
                .map(|p| p.content)
                .unwrap_or_default();
            let suggested = api
                .channel_recommendations(0, Some(false), Some(true))
                .await
                .map(|p| p.content)
                .unwrap_or_default();
            (mine, suggested)
        },
        move |(mine, suggested)| {
            let Some(window) = weak.upgrade() else { return };
            if state.borrow().generation != generation {
                return;
            }
            window.set_feed_loading(false);
            let count = i32::try_from(mine.len()).unwrap_or(0);
            let mut all = mine;
            all.extend(suggested);
            let model = channel_model(&all, &http);
            window.set_feed_channels(slint::ModelRc::from(Rc::clone(&model)));
            window.set_subscription_count(count);
            let mut state = state.borrow_mut();
            state.channels = all;
            state.channel_items = Some(model);
        },
    );
}

/// Opens a channel's own page from one of its posts.
pub fn open_post_channel(
    window: &MainWindow,
    state: &Rc<RefCell<FeedState>>,
    client: &Client,
    http: reqwest::Client,
    index: usize,
) {
    let Some(channel) = state
        .borrow()
        .articles
        .get(index)
        .map(|a| a.channel.clone())
    else {
        return;
    };
    open_channel(window, state, client, http, channel);
}

/// Opens a channel's own page from the channels tab.
pub fn open_listed_channel(
    window: &MainWindow,
    state: &Rc<RefCell<FeedState>>,
    client: &Client,
    http: reqwest::Client,
    index: usize,
) {
    let Some(channel) = state.borrow().channels.get(index).cloned() else {
        return;
    };
    open_channel(window, state, client, http, channel);
}

/// Opens a channel's page from elsewhere: a search that found it.
pub fn open_found_channel(
    window: &MainWindow,
    state: &Rc<RefCell<FeedState>>,
    client: &Client,
    http: reqwest::Client,
    channel: Channel,
) {
    open_channel(window, state, client, http, channel);
}

fn open_channel(
    window: &MainWindow,
    state: &Rc<RefCell<FeedState>>,
    client: &Client,
    http: reqwest::Client,
    channel: Channel,
) {
    if channel.id <= 0 {
        return;
    }
    let id = channel.id;
    let generation = {
        let mut state = state.borrow_mut();
        state.open_channel = Some(channel.clone());
        state.next_generation()
    };
    show_open_channel(window, state, &channel, &http);
    window.set_channel_open(true);
    window.set_posts(slint::ModelRc::new(VecModel::<FeedPost>::default()));
    window.set_feed_loading(true);

    // The channel in full, for its description and the account's standing
    // with it, and its posts.
    let weak = window.as_weak();
    let state = Rc::clone(state);
    tasks::spawn_session(
        client,
        |api| async move { (api.channel(id).await, api.channel_articles(id, 0).await) },
        move |(channel, posts)| {
            let Some(window) = weak.upgrade() else { return };
            if state.borrow().generation != generation {
                return;
            }
            window.set_feed_loading(false);
            if let Ok(channel) = channel {
                show_open_channel(&window, &state, &channel, &http);
                state.borrow_mut().open_channel = Some(channel);
            }
            match posts {
                Ok(page) => show(&window, &state, page.content, generation, http),
                Err(error) => tracing::warn!(%error, id, "the channel's posts were not loaded"),
            }
        },
    );
}

/// The channel whose page is open: id and title.
#[must_use]
pub fn open_channel_of(state: &Rc<RefCell<FeedState>>) -> Option<(i64, String)> {
    state
        .borrow()
        .open_channel
        .as_ref()
        .map(|c| (c.id, c.title.clone()))
}

/// Back from a channel's page to the tab it was opened from.
pub fn close_channel(
    window: &MainWindow,
    state: &Rc<RefCell<FeedState>>,
    client: &Client,
    http: reqwest::Client,
    signed_in: bool,
) {
    open(window, state, client, http, signed_in);
}

/// Follows or stops following a channel — the open one with -1, else a row.
pub fn toggle_channel_subscription(
    window: &MainWindow,
    state: &Rc<RefCell<FeedState>>,
    client: &Client,
    http: reqwest::Client,
    index: i32,
) {
    let Some(channel) = channel_at(state, index) else {
        return;
    };
    let (id, now) = (channel.id, !channel.is_subscribed);
    update_channel(window, state, &http, index, |c| c.is_subscribed = now);
    mark_channel(state, id, now);

    let weak = window.as_weak();
    let state = Rc::clone(state);
    tasks::spawn_session(
        client,
        |api| async move {
            if now {
                api.channel_subscribe(id).await
            } else {
                api.channel_unsubscribe(id).await
            }
        },
        move |result| {
            let Err(error) = result else { return };
            tracing::warn!(%error, id, "the subscription was not changed");
            let Some(window) = weak.upgrade() else { return };
            update_channel(&window, &state, &http, index, |c| c.is_subscribed = !now);
            mark_channel(&state, id, !now);
        },
    );
}

/// Mutes or unmutes a channel — the open one with -1, else a row.
pub fn toggle_channel_mute(
    window: &MainWindow,
    state: &Rc<RefCell<FeedState>>,
    client: &Client,
    http: reqwest::Client,
    index: i32,
) {
    let Some(channel) = channel_at(state, index) else {
        return;
    };
    let (id, now) = (channel.id, !channel.is_muted);
    update_channel(window, state, &http, index, |c| c.is_muted = now);

    let weak = window.as_weak();
    let state = Rc::clone(state);
    tasks::spawn_session(
        client,
        |api| async move {
            if now {
                api.channel_mute(id).await
            } else {
                api.channel_unmute(id).await
            }
        },
        move |result| {
            let Err(error) = result else { return };
            tracing::warn!(%error, id, "the channel was not muted");
            let Some(window) = weak.upgrade() else { return };
            update_channel(&window, &state, &http, index, |c| c.is_muted = !now);
        },
    );
}

fn channel_at(state: &Rc<RefCell<FeedState>>, index: i32) -> Option<Channel> {
    let state = state.borrow();
    if index < 0 {
        state.open_channel.clone()
    } else {
        usize::try_from(index)
            .ok()
            .and_then(|at| state.channels.get(at))
            .cloned()
    }
}

/// Changes one channel — the open one with -1, else a row — and redraws it.
fn update_channel(
    window: &MainWindow,
    state: &Rc<RefCell<FeedState>>,
    http: &reqwest::Client,
    index: i32,
    change: impl Fn(&mut Channel),
) {
    let mut guard = state.borrow_mut();
    if index < 0 {
        if let Some(channel) = guard.open_channel.as_mut() {
            change(channel);
            let channel = channel.clone();
            drop(guard);
            show_open_channel(window, state, &channel, http);
        }
        return;
    }
    let Ok(at) = usize::try_from(index) else {
        return;
    };
    let model = guard.channel_items.clone();
    if let Some(channel) = guard.channels.get_mut(at) {
        change(channel);
        if let Some(model) = model
            && let Some(mut item) = model.row_data(at)
        {
            item.subscribed = channel.is_subscribed;
            item.muted = channel.is_muted;
            model.set_row_data(at, item);
        }
    }
}

fn channel_item(channel: &Channel) -> ChannelItem {
    ChannelItem {
        title: channel.title.as_str().into(),
        description: channel.description.as_str().into(),
        avatar: slint::Image::default(),
        avatar_loaded: false,
        subscribers: count(channel.subscriber_count),
        subscribed: channel.is_subscribed,
        muted: channel.is_muted,
        blog: channel.is_blog,
        verified: channel.is_verified,
        manageable: channel.is_creator || channel.is_administrator_or_higher,
    }
}

/// Whether the channel page is still the one a picture was fetched for: the
/// same channel, showing the same picture. Another channel's late answer would
/// otherwise put its face on this one.
fn shows_avatar_of(state: &FeedState, id: i64, avatar: &str) -> bool {
    state
        .open_channel
        .as_ref()
        .is_some_and(|c| c.id == id && c.avatar == avatar)
}

fn show_open_channel(
    window: &MainWindow,
    state: &Rc<RefCell<FeedState>>,
    channel: &Channel,
    http: &reqwest::Client,
) {
    window.set_open_channel_item(channel_item(channel));
    window.set_feed_can_write(
        channel.is_creator
            || channel.is_administrator_or_higher
            || channel.is_article_suggestion_enabled,
    );
    if channel.avatar.starts_with("http") {
        let state = Rc::clone(state);
        let id = channel.id;
        let avatar = channel.avatar.clone();
        let weak = window.as_weak();
        tasks::spawn(
            tasks::fetch_image(http.clone(), channel.avatar.clone()),
            move |result| {
                let (Some(window), Ok(buffer)) = (weak.upgrade(), result) else {
                    return;
                };
                if !shows_avatar_of(&state.borrow(), id, &avatar) {
                    return;
                }
                let mut item = window.get_open_channel_item();
                item.avatar = slint::Image::from_rgba8(buffer);
                item.avatar_loaded = true;
                window.set_open_channel_item(item);
            },
        );
    }
}

fn channel_model(channels: &[Channel], http: &reqwest::Client) -> Rc<VecModel<ChannelItem>> {
    let model = Rc::new(VecModel::from(
        channels.iter().map(channel_item).collect::<Vec<_>>(),
    ));
    for (index, channel) in channels.iter().enumerate() {
        if !channel.avatar.starts_with("http") {
            continue;
        }
        let model = Rc::clone(&model);
        tasks::spawn(
            tasks::fetch_image(http.clone(), channel.avatar.clone()),
            move |result| {
                let Ok(buffer) = result else { return };
                if let Some(mut item) = model.row_data(index) {
                    item.avatar = slint::Image::from_rgba8(buffer);
                    item.avatar_loaded = true;
                    model.set_row_data(index, item);
                }
            },
        );
    }
    model
}

/// The whole post at a row, for the editor.
#[must_use]
pub fn post_at(state: &Rc<RefCell<FeedState>>, index: usize) -> Option<Article> {
    state.borrow().articles.get(index).cloned()
}

/// The channel whose page is open, whole.
#[must_use]
pub fn open_channel_whole(state: &Rc<RefCell<FeedState>>) -> Option<Channel> {
    state.borrow().open_channel.clone()
}

/// Reads again whatever the feed is showing: the open channel, or the tab.
pub fn reload(
    window: &MainWindow,
    state: &Rc<RefCell<FeedState>>,
    client: &Client,
    http: reqwest::Client,
    signed_in: bool,
) {
    let showing = state.borrow().open_channel.clone();
    match showing {
        Some(channel) => open_channel(window, state, client, http, channel),
        None => open(window, state, client, http, signed_in),
    }
}

/// Pins a post at the top of its channel, or unpins it.
pub fn toggle_pin(
    window: &MainWindow,
    state: &Rc<RefCell<FeedState>>,
    client: &Client,
    http: reqwest::Client,
    index: usize,
) {
    let Some((id, now)) = state
        .borrow()
        .articles
        .get(index)
        .map(|a| (a.id, !a.is_pinned))
    else {
        return;
    };
    let weak = window.as_weak();
    let state = Rc::clone(state);
    let again = client.clone();
    tasks::spawn_session(
        client,
        |api| async move { api.article_pin(id, now).await },
        move |result| {
            let Some(window) = weak.upgrade() else { return };
            match result {
                // Read again: a pin moves the post, and may unpin another.
                Ok(()) => reload(&window, &state, &again, http, true),
                Err(error) => tracing::warn!(%error, id, "the post was not pinned"),
            }
        },
    );
}

/// Deletes a post. The card has asked twice.
pub fn delete_post(
    window: &MainWindow,
    state: &Rc<RefCell<FeedState>>,
    client: &Client,
    index: usize,
) {
    let Some(id) = state.borrow().articles.get(index).map(|a| a.id) else {
        return;
    };
    let weak = window.as_weak();
    let state = Rc::clone(state);
    tasks::spawn_session(
        client,
        |api| async move { api.article_delete(id).await },
        move |result| {
            if let Err(error) = result {
                tracing::warn!(%error, id, "the post was not deleted");
                return;
            }
            if weak.upgrade().is_none() {
                return;
            }
            // Off the screen where it still is: by id, since rows may have moved.
            let mut state = state.borrow_mut();
            let Some(at) = state.articles.iter().position(|a| a.id == id) else {
                return;
            };
            state.articles.remove(at);
            if let Some(model) = &state.posts
                && at < model.row_count()
            {
                model.remove(at);
            }
        },
    );
}

/// The post a row of the feed stands for: its id and a title for the
/// comment sheet — the channel's name, which is what heads the post.
#[must_use]
pub fn article_at(state: &Rc<RefCell<FeedState>>, index: usize) -> Option<(i64, String)> {
    let state = state.borrow();
    let article = state.articles.get(index)?;
    let name = if article.channel.is_blog && !article.author.login.is_empty() {
        article.author.login.clone()
    } else {
        article.channel.title.clone()
    };
    Some((article.id, name))
}

/// The post as the feed has already drawn it, for the full-window view.
#[must_use]
pub fn drawn_post_at(state: &Rc<RefCell<FeedState>>, index: usize) -> Option<FeedPost> {
    state.borrow().posts.as_ref()?.row_data(index)
}

/// Replaces the preview the feed carries with the whole article once it has
/// been fetched. The card and the opened sheet share the text.
pub fn set_post_text(state: &Rc<RefCell<FeedState>>, index: usize, text: &str) {
    let state = state.borrow();
    if let Some(model) = &state.posts
        && let Some(mut post) = model.row_data(index)
    {
        post.text = text.into();
        model.set_row_data(index, post);
    }
}

/// Switches between the account's own feed and the latest from everywhere.
pub fn select_tab(
    window: &MainWindow,
    state: &Rc<RefCell<FeedState>>,
    client: &Client,
    http: reqwest::Client,
    signed_in: bool,
    index: i32,
) {
    state.borrow_mut().tab = Tab::at(index);
    open(window, state, client, http, signed_in);
}

/// Follows or stops following the channel a post came from.
///
/// Every post from that channel changes at once, before the server has
/// answered: the button is under the pointer, and a second of nothing is
/// a second of wondering whether the click landed. If the server refuses,
/// the posts are put back.
pub fn toggle_subscription(
    window: &MainWindow,
    state: &Rc<RefCell<FeedState>>,
    client: &Client,
    index: i32,
) {
    let Some((channel_id, now_subscribed)) = ({
        let state = state.borrow();
        usize::try_from(index)
            .ok()
            .and_then(|at| state.articles.get(at))
            .map(|article| (article.channel.id, !article.channel.is_subscribed))
    }) else {
        return;
    };

    mark_channel(state, channel_id, now_subscribed);

    let weak = window.as_weak();
    let state = Rc::clone(state);
    tasks::spawn_session(
        client,
        |api| async move {
            if now_subscribed {
                api.channel_subscribe(channel_id).await
            } else {
                api.channel_unsubscribe(channel_id).await
            }
        },
        move |result| {
            if weak.upgrade().is_none() {
                return;
            }
            if let Err(error) = result {
                tracing::warn!(%error, channel_id, "the subscription was not changed");
                mark_channel(&state, channel_id, !now_subscribed);
            }
        },
    );
}

/// The account's vote on a post, on the service's scale: 1 down, 2 up, 0 none.
const DOWN: i32 = 1;
const UP: i32 = 2;

/// Rates a post up or down, or takes the rating back when the account had
/// already given that one. The score moves at once, and goes back if the
/// server refuses.
pub fn vote_post(
    window: &MainWindow,
    state: &Rc<RefCell<FeedState>>,
    client: &Client,
    index: i32,
    vote: i32,
) {
    let Ok(at) = usize::try_from(index) else {
        return;
    };
    let cast = match vote {
        UP => CommentVote::Up,
        DOWN => CommentVote::Down,
        _ => return,
    };
    let Some((article_id, before_vote, before_count)) = state
        .borrow()
        .articles
        .get(at)
        .map(|a| (a.id, a.vote, a.vote_count))
    else {
        return;
    };
    let after_vote = if before_vote == vote { 0 } else { vote };
    let after_count = recount(before_count, before_vote, after_vote);

    set_vote(state, at, after_vote, after_count);

    let weak = window.as_weak();
    let state = Rc::clone(state);
    tasks::spawn_session(
        client,
        // The official client sends the arrow pressed either way: the service
        // takes a vote it already has as taking it back. A 0 is not sent.
        |api| async move { api.article_vote(article_id, cast).await },
        move |result| {
            if weak.upgrade().is_none() {
                return;
            }
            match result {
                Ok(()) => tracing::info!(article_id, vote = after_vote, "post rated"),
                Err(error) => {
                    tracing::warn!(%error, article_id, vote, "the rating was not counted");
                    set_vote(&state, at, before_vote, before_count);
                    // A deliberate refusal, as opposed to a network failure,
                    // is said under the post rather than undone silently.
                    if matches!(error, anirust_api::Error::Api { .. }) {
                        mark_refused(&state, at);
                    }
                }
            }
        },
    );
}

/// A post's score after the account's vote changes from `before` to `after`:
/// an up vote is worth one, a down vote minus one. Turning a down vote into
/// an up one moves it by two.
fn recount(score: i64, before: i32, after: i32) -> i64 {
    let worth = |vote: i32| match vote {
        UP => 1,
        DOWN => -1,
        _ => 0,
    };
    score - worth(before) + worth(after)
}

/// Says under a post that the service would not take the account's rating.
///
/// The official client sends headers that vouch for the app itself — a
/// signature and an encrypted session value — and the service appears to ask
/// for them before it counts a rating. This client sends its own name and
/// nothing it would have to fake, so the service may refuse; the reader
/// should know that rather than see the arrow quietly go dark again.
fn mark_refused(state: &Rc<RefCell<FeedState>>, at: usize) {
    let state = state.borrow();
    if let Some(model) = state.posts.clone()
        && let Some(mut post) = model.row_data(at)
    {
        post.vote_refused = true;
        model.set_row_data(at, post);
    }
}

fn set_vote(state: &Rc<RefCell<FeedState>>, at: usize, vote: i32, count_now: i64) {
    let mut state = state.borrow_mut();
    let Some(article) = state.articles.get_mut(at) else {
        return;
    };
    article.vote = vote;
    article.vote_count = count_now;
    if let Some(model) = state.posts.clone()
        && let Some(mut post) = model.row_data(at)
    {
        post.my_vote = vote;
        post.votes = count(count_now);
        model.set_row_data(at, post);
    }
}

/// Sets whether a channel is followed, on every post of it and on screen.
fn mark_channel(state: &Rc<RefCell<FeedState>>, channel_id: i64, subscribed: bool) {
    let mut state = state.borrow_mut();
    let Some(model) = state.posts.clone() else {
        return;
    };
    for (at, article) in state.articles.iter_mut().enumerate() {
        if article.channel.id != channel_id {
            continue;
        }
        article.channel.is_subscribed = subscribed;
        if let Some(mut post) = model.row_data(at) {
            post.subscribed = subscribed;
            model.set_row_data(at, post);
        }
    }
}

/// Puts a page of posts on the screen and starts fetching their pictures.
fn show(
    window: &MainWindow,
    state: &Rc<RefCell<FeedState>>,
    articles: Vec<Article>,
    generation: u64,
    http: reqwest::Client,
) {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| {
            i64::try_from(since.as_secs()).unwrap_or(i64::MAX)
        });

    // Deleted posts arrive as tombstones; there is nothing to read in one.
    let articles: Vec<Article> = articles.into_iter().filter(|a| !a.is_deleted).collect();
    let me = state.borrow().me();
    let posts: Vec<FeedPost> = articles.iter().map(|a| post_for(a, now, me)).collect();
    let model = Rc::new(VecModel::from(posts));
    window.set_posts(slint::ModelRc::from(Rc::clone(&model)));

    let images: Vec<(String, Option<String>)> = articles
        .iter()
        .map(|article| (avatar_of(article), article.first_image()))
        .collect();
    {
        let mut state = state.borrow_mut();
        state.articles = articles;
        state.posts = Some(Rc::clone(&model));
    }

    for (index, (avatar, picture)) in images.into_iter().enumerate() {
        load_image(
            state,
            &model,
            index,
            generation,
            http.clone(),
            avatar,
            |post, image| {
                post.channel_avatar = image;
                post.channel_avatar_loaded = true;
            },
        );
        if let Some(picture) = picture {
            load_image(
                state,
                &model,
                index,
                generation,
                http.clone(),
                picture,
                |post, image| {
                    post.picture = image;
                    post.picture_loaded = true;
                },
            );
        }
    }
}

/// One post as the screen shows it.
fn post_for(article: &Article, now: i64, me: i64) -> FeedPost {
    let own = me > 0 && article.author.id == me;
    // The channel's runners may pin and remove what is in it.
    let runs = article.channel.is_creator || article.channel.is_administrator_or_higher;
    let channel = &article.channel;
    // A personal blog is a channel named after its owner; the owner's name is
    // the one a reader knows, so that is the one shown.
    let name = if channel.is_blog && !article.author.login.is_empty() {
        article.author.login.clone()
    } else {
        channel.title.clone()
    };

    FeedPost {
        channel: name.into(),
        channel_avatar: slint::Image::default(),
        channel_avatar_loaded: false,
        subscribed: channel.is_subscribed,
        can_subscribe: !channel.is_blog && channel.id > 0,
        minutes_ago: crate::session::minutes_since(article.creation_date, now),
        text: article.plain_text().into(),
        picture: slint::Image::default(),
        picture_loaded: false,
        has_picture: article.first_image().is_some(),
        picture_ratio: article.first_image_ratio().unwrap_or(0.0),
        comments: count(article.comment_count),
        votes: count(article.vote_count),
        my_vote: article.vote,
        vote_refused: false,
        pinned: article.is_pinned,
        can_edit: own,
        can_delete: own || runs,
        can_pin: runs || (own && article.channel.is_blog),
    }
}

/// The face beside a post: the channel's own picture, or the blog owner's.
fn avatar_of(article: &Article) -> String {
    if article.channel.avatar.is_empty() {
        article.author.avatar.clone()
    } else {
        article.channel.avatar.clone()
    }
}

/// A count as the interface carries it. No integer wider than 32 bits crosses
/// into Slint, and nothing here gets near one.
fn count(value: i64) -> i32 {
    i32::try_from(value.max(0)).unwrap_or(i32::MAX)
}

/// Fetches one picture and drops it into its post, unless the feed has moved
/// on since it was asked for.
fn load_image(
    state: &Rc<RefCell<FeedState>>,
    model: &Rc<VecModel<FeedPost>>,
    index: usize,
    generation: u64,
    http: reqwest::Client,
    url: String,
    apply: fn(&mut FeedPost, slint::Image),
) {
    if url.is_empty() || !url.starts_with("http") {
        return;
    }
    let state = Rc::clone(state);
    let model = Rc::clone(model);

    tasks::spawn(tasks::fetch_image(http, url), move |result| {
        if state.borrow().generation != generation {
            return;
        }
        let Ok(buffer) = result else { return };
        let Some(mut post) = model.row_data(index) else {
            return;
        };
        apply(&mut post, slint::Image::from_rgba8(buffer));
        model.set_row_data(index, post);
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use anirust_api::{Channel, ProfileSlim};

    #[test]
    fn a_vote_moves_the_score_by_what_the_old_vote_was_worth() {
        assert_eq!(recount(10, 0, UP), 11);
        assert_eq!(recount(10, UP, 0), 9);
        assert_eq!(
            recount(10, DOWN, UP),
            12,
            "a down vote turned into an up vote"
        );
        assert_eq!(
            recount(10, UP, DOWN),
            8,
            "an up vote turned into a down vote"
        );
        assert_eq!(recount(10, DOWN, 0), 11);
    }

    #[test]
    fn a_tab_index_names_the_same_tab_back() {
        for tab in [Tab::Mine, Tab::Latest, Tab::Channels] {
            assert_eq!(Tab::at(tab.index()), tab);
        }
        assert_eq!(Tab::at(7), Tab::Mine);
    }

    #[test]
    fn a_blog_is_named_after_its_owner_and_cannot_be_subscribed_to() {
        let article = Article {
            channel: Channel {
                id: 5,
                title: "Блог".into(),
                is_blog: true,
                ..Channel::default()
            },
            author: ProfileSlim {
                login: "mrFrok".into(),
                ..ProfileSlim::default()
            },
            ..Article::default()
        };
        let post = post_for(&article, 0, 0);
        assert_eq!(post.channel.as_str(), "mrFrok");
        assert!(!post.can_subscribe);
    }

    #[test]
    fn a_channel_is_named_after_itself() {
        let article = Article {
            channel: Channel {
                id: 9,
                title: "GDA | News".into(),
                is_subscribed: true,
                ..Channel::default()
            },
            ..Article::default()
        };
        let post = post_for(&article, 0, 0);
        assert_eq!(post.channel.as_str(), "GDA | News");
        assert!(post.can_subscribe);
        assert!(post.subscribed);
    }

    #[test]
    fn a_picture_goes_only_to_the_channel_it_was_fetched_for() {
        let mut state = FeedState::default();
        assert!(!shows_avatar_of(&state, 1, "a"), "no channel is open");

        state.open_channel = Some(Channel {
            id: 1,
            avatar: "a".into(),
            ..Channel::default()
        });
        assert!(shows_avatar_of(&state, 1, "a"));

        // Another channel opened while the first picture was still out.
        state.open_channel = Some(Channel {
            id: 2,
            avatar: "b".into(),
            ..Channel::default()
        });
        assert!(!shows_avatar_of(&state, 1, "a"));

        // Back to the tab: there is no page for the picture to land on.
        state.open_channel = None;
        assert!(!shows_avatar_of(&state, 1, "a"));
    }
}
