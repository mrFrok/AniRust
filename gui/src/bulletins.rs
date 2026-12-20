// SPDX-License-Identifier: GPL-3.0-or-later

//! Home announcements. Keep personal action URLs out of the UI model and disk.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::rc::Rc;
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::Value;
use slint::{ComponentHandle, Model, ModelRc, VecModel};

use crate::{App, BulletinItem, MainWindow, collections, collections_context, release, tasks};

#[derive(Default)]
struct Board {
    items: Vec<Value>,
    hidden: BTreeMap<u64, u64>,
    refreshing: bool,
}

const RECAP: &str = "https://anixart-app.com/recap/";

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn text(value: &Value) -> &str {
    value.as_str().unwrap_or_default().trim()
}

fn actions(item: &Value) -> impl Iterator<Item = (&str, &Value)> {
    let buttons = item["buttons"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|b| (text(&b["text"]), &b["action"]));
    let main = &item["action"];
    let distinct = !item["buttons"]
        .as_array()
        .is_some_and(|buttons| buttons.iter().any(|button| button["action"] == *main));
    buttons
        .chain(distinct.then_some(("", main)))
        .filter(|(_, action)| {
            let value = text(&action["value"]);
            match action["type"].as_i64() {
                Some(1 | 2) => !value.is_empty(),
                Some(3 | 4) => value.parse::<i64>().is_ok_and(|id| id > 0),
                Some(5) if value.starts_with(RECAP) => {
                    value.split_once('#').is_some_and(|(_, fragment)| {
                        fragment
                            .split('&')
                            .any(|part| part.strip_prefix("k=").is_some_and(|key| !key.is_empty()))
                    })
                }
                Some(5) => release::is_web_link(value),
                _ => false,
            }
        })
        .take(2)
}

fn recap(item: &Value) -> bool {
    actions(item)
        .any(|(_, action)| action["type"] == 5 && text(&action["value"]).starts_with(RECAP))
}

impl Board {
    fn filter(&mut self, time: u64) {
        self.hidden.retain(|_, until| *until > time);
        self.items.retain(|item| {
            let id = item["id"].as_u64().unwrap_or_default();
            let mut end = item["ends_at"].as_u64().unwrap_or_default();
            if end > 1_000_000_000_000 {
                end /= 1000;
            }
            id > 0
                && !self.hidden.contains_key(&id)
                && (end == 0 || end > time)
                && (!text(&item["title"]).is_empty() || !text(&item["text"]).is_empty())
        });
        self.items.sort_by_key(|item| !recap(item));
    }

    fn show(&self, window: &MainWindow, http: &reqwest::Client) {
        let rows = self
            .items
            .iter()
            .map(|item| {
                let labels = actions(item)
                    .map(|(label, _)| label.into())
                    .collect::<Vec<_>>();
                BulletinItem {
                    art: Default::default(),
                    title: text(&item["title"]).into(),
                    body: text(&item["text"]).into(),
                    dismissible: item["dismissible"].as_bool().unwrap_or(true),
                    actions: ModelRc::new(VecModel::from(labels)),
                    recap: recap(item),
                }
            })
            .collect::<Vec<_>>();
        let rows = Rc::new(VecModel::from(rows));
        window.set_bulletins(rows.clone().into());
        for (index, item) in self.items.iter().enumerate() {
            let url = text(&item["icon"]["url"]);
            if url.starts_with("https://") {
                let model = Rc::downgrade(&rows);
                tasks::fetch_into(window, http.clone(), url.to_owned(), move |_, art| {
                    if let Some(model) = model.upgrade()
                        && let Some(mut item) = model.row_data(index)
                    {
                        item.art = art;
                        model.set_row_data(index, item);
                    }
                });
            }
        }
    }
}

pub fn wire(window: &MainWindow, app: &Rc<App>) {
    let board = Rc::new(RefCell::new(Board::default()));
    let path = dirs::data_dir().map(|p| p.join("anirust/hidden-bulletins.json"));
    if let Some(data) = path.as_ref().and_then(|p| std::fs::read(p).ok()) {
        board.borrow_mut().hidden = serde_json::from_slice(&data).unwrap_or_default();
    }
    window.on_refresh_bulletins({
        let weak = window.as_weak();
        let board = board.clone();
        let client = app.client.clone();
        let http = app.http.clone();
        move |reset| {
            let Some(window) = weak.upgrade() else { return };
            if !reset && board.borrow().refreshing {
                return;
            }
            board.borrow_mut().refreshing = true;
            if reset {
                board.borrow_mut().items.clear();
                window.set_bulletins(Default::default());
                window.set_bulletin_message(Default::default());
            }
            let weak = weak.clone();
            let board = board.clone();
            let http = http.clone();
            tasks::spawn_session(
                &client,
                |api| async move { api.config_bulletins().await },
                move |result| {
                    let Some(window) = weak.upgrade() else { return };
                    let mut board = board.borrow_mut();
                    board.refreshing = false;
                    let mut previous = None;
                    let count = board.items.len();
                    if let Ok(mut response) = result {
                        window.set_bulletin_seconds(
                            response["refresh_seconds"]
                                .as_i64()
                                .unwrap_or(60)
                                .clamp(30, 86400) as i32,
                        );
                        if let Some(Value::Array(items)) =
                            response.get_mut("bulletins").map(Value::take)
                        {
                            previous = Some(std::mem::replace(&mut board.items, items));
                        }
                    }
                    board.filter(now());
                    if board.items.len() != count || previous.is_some_and(|old| board.items != old)
                    {
                        board.show(&window, &http);
                    }
                },
            );
        }
    });
    window.on_bulletin_action({
        let weak = window.as_weak();
        let app = app.clone();
        move |row, index| {
            let Some(window) = weak.upgrade() else { return };
            let mut board = board.borrow_mut();
            let Some(item) = board.items.get(row as usize) else {
                return;
            };
            if index == -1 && item["dismissible"].as_bool().unwrap_or(true) {
                let id = item["id"].as_u64().unwrap_or_default();
                let until = match item["dismiss_hours"].as_u64() {
                    None | Some(0) => u64::MAX,
                    Some(hours) => now().saturating_add(hours.saturating_mul(3600)),
                };
                board.hidden.insert(id, until);
                board.filter(now());
                board.show(&window, &app.http);
                if let Some(path) = &path {
                    if let Some(parent) = path.parent() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                    if let Ok(data) = serde_json::to_vec(&board.hidden)
                        && let Err(error) = std::fs::write(path, data)
                    {
                        tracing::warn!(%error, "could not remember dismissed announcements");
                    }
                }
                return;
            }
            let Some((_, action)) = actions(item).nth(index as usize) else {
                return;
            };
            let value = text(&action["value"]);
            match action["type"].as_i64() {
                Some(1 | 2) => window.set_bulletin_message(value.into()),
                Some(3) => {
                    window.set_screen("release".into());
                    release::load(
                        &window,
                        &app.release,
                        app.client.clone(),
                        app.http.clone(),
                        value.parse().unwrap_or_default(),
                    );
                }
                Some(4) => collections::open(
                    &collections_context(&window, &app),
                    anirust_api::Collection {
                        id: value.parse().unwrap_or_default(),
                        ..Default::default()
                    },
                ),
                Some(5) => release::open_in_browser(value),
                _ => {}
            }
        }
    });
    window.invoke_refresh_bulletins(true);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn recap_keeps_its_fragment_and_precedes_other_visible_announcements() {
        let url = "https://anixart-app.com/recap/2026#k=test&t=dark";
        let action = json!({"type":5, "value":url});
        let mut board = Board {
            items: vec![
                json!({"id":1, "text":"news"}),
                json!({"id":2, "text":"expired", "ends_at":1_760_000_000_000_u64}),
                json!({"id":3, "text":"hidden"}),
                json!({"id":4, "title":"recap", "action":action,
                       "buttons":[{"text":"Open", "action":action}]}),
                json!({"id":5, "text":"   "}),
            ],
            hidden: BTreeMap::from([(1, 100), (3, u64::MAX)]),
            ..Default::default()
        };
        board.filter(1_770_000_000);
        assert_eq!(board.items.len(), 2);
        assert_eq!(
            actions(&board.items[0]).collect::<Vec<_>>(),
            [("Open", &action)]
        );
        assert_eq!(board.items[1]["id"], 1);
    }

    #[test]
    fn unsafe_and_unsupported_actions_have_no_button() {
        let item = json!({"buttons":[
            {"action":{"type":5,"value":"file:///tmp/test"}},
            {"action":{"type":5,"value":"https://anixart-app.com/recap/2026"}},
            {"action":{"type":3,"value":"0"}},
            {"action":{"type":7,"value":"icon"}},
            {"action":{"type":4,"value":"12"},"text":"Collection"}
        ]});
        assert_eq!(
            actions(&item).map(|a| a.0).collect::<Vec<_>>(),
            ["Collection"]
        );
    }
}
