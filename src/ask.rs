//! The dialog before data is loaded from a server: which of its choices to load, and what is secret.

use crate::{
    config::{Choices, Config, SourceConfig},
    source::{self, Request, Values},
    theme::Theme,
    zone::{self, Zone},
};
use eframe::egui::{self, Align, Button, ComboBox, Id, Key, Layout, PopupCloseBehavior, RichText, TextEdit, Ui, vec2};
use std::{collections::BTreeMap, path::PathBuf, sync::mpsc};

const FIELD: f32 = 270.0;

type List = Result<Vec<String>, String>;

enum Listing {
    Waiting(mpsc::Receiver<List>),
    There(List),
}

pub struct Ask {
    config: PathBuf,
    name: String,
    source: SourceConfig,
    zone: Zone,
    order: Vec<String>,
    values: Values,
    secrets: Values,
    /// The secrets to show a field for.
    wanted: Vec<String>,
    until: String,
    /// The entries for a choice, by its name and the values that they depend on.
    lists: BTreeMap<(String, Vec<String>), Listing>,
    /// What the open list is searched for, and the choice that it belongs to.
    filter: (String, String),
    /// The first field has had the cursor.
    begun: bool,
}

pub enum Answer {
    Open(Request),
    Cancel,
}

/// A name from a config at the beginning of a line.
fn capital(name: &str) -> String {
    let mut chars = name.chars();
    chars.next().map_or(String::new(), |c| c.to_uppercase().chain(chars).collect())
}

fn zone_name(zone: Zone) -> String {
    if zone == Zone::UTC { "UTC".into() } else { format!("UTC{}", String::from(zone)) }
}

impl Ask {
    /// `last` is what was chosen the last time. After a failure, the secrets are asked for `again`.
    pub fn new(config: &Config, last: Option<&Values>, again: bool) -> Option<Self> {
        let source = config.source.clone()?;
        let secrets = source::known_secrets(&source);
        let needed = source::secrets(&source);
        let mut values = last.cloned().unwrap_or_default();
        values.retain(|name, _| source.choices.contains_key(name));
        Some(Self {
            config: config.path.clone()?,
            name: config.name.clone(),
            // Like on the axis.
            zone: config.time.zone.unwrap_or(Zone::UTC),
            order: source::order(&source).ok()?.into_iter().cloned().collect(),
            wanted: needed.into_iter().filter(|n| again || !secrets.contains_key(n)).collect(),
            values,
            secrets,
            source,
            until: String::new(),
            lists: BTreeMap::new(),
            filter: Default::default(),
            begun: false,
        })
    }

    /// The request, if there is nothing to ask the user.
    pub fn settled(&self) -> Option<Request> {
        (self.order.is_empty() && self.wanted.is_empty()).then(|| self.request(None))
    }

    fn request(&self, until: Option<i64>) -> Request {
        Request { config: self.config.clone(), name: self.name.clone(), values: self.values.clone(), until }
    }

    /// The entries of a choice, or what is in the way.
    fn list(&mut self, ctx: &egui::Context, name: &String) -> Result<Vec<String>, String> {
        let needs = match &self.source.choices[name] {
            Choices::List(list) => return Ok(list.clone()),
            Choices::Fetched { url, .. } => source::needs(url),
        };
        let mut key = Vec::new();
        for (secret, need) in needs {
            let all = if secret { &self.secrets } else { &self.values };
            let value = all.get(&need).filter(|v| !v.is_empty());
            key.push(
                value.ok_or_else(|| format!("{} the {need} first", if secret { "Enter" } else { "Choose" }))?.clone(),
            );
        }
        // Headers may need secrets, too.
        if let Some(missing) = self.wanted.iter().find(|n| self.secrets.get(*n).is_none_or(String::is_empty)) {
            return Err(format!("Enter the {missing} first"));
        }
        key.extend(self.wanted.iter().map(|n| self.secrets[n].clone()));
        let listing = self.lists.entry((name.clone(), key)).or_insert_with(|| {
            let (tx, rx) = mpsc::channel();
            let (source, name) = (self.source.clone(), name.clone());
            let (values, secrets, ctx) = (self.values.clone(), self.secrets.clone(), ctx.clone());
            std::thread::spawn(move || {
                let _ = tx.send(source::list(&source, &name, &values, &secrets));
                ctx.request_repaint();
            });
            Listing::Waiting(rx)
        });
        if let Listing::Waiting(rx) = listing {
            match rx.try_recv() {
                Ok(list) => *listing = Listing::There(list),
                Err(mpsc::TryRecvError::Empty) => return Err("Loading …".into()),
                Err(_) => *listing = Listing::There(Err("Loading stopped unexpectedly".into())),
            }
        }
        let Listing::There(list) = listing else { unreachable!() };
        list.clone()
    }

    /// Returns whether something is chosen.
    fn choice(&mut self, ui: &mut Ui, theme: &Theme, name: &String) -> bool {
        let list = match self.list(ui.ctx(), name) {
            Ok(list) if list.is_empty() => Err("There is nothing to choose from".to_owned()),
            list => list,
        };
        let list = match list {
            Ok(list) => list,
            Err(e) => {
                ui.add(egui::Label::new(RichText::new(e).color(theme.overlay)).wrap());
                return false;
            }
        };
        // What was chosen for another server or before may be gone.
        if self.values.get(name).is_some_and(|v| !list.contains(v)) {
            self.values.remove(name);
        }
        if let ([only], None) = (list.as_slice(), self.values.get(name)) {
            self.values.insert(name.clone(), only.clone());
        }
        let now = self.values.get(name).cloned();
        let id = Id::unique(("choice", name));
        let combo = ComboBox::from_id_salt(id).selected_text(now.as_deref().unwrap_or("Choose …")).width(FIELD);
        let mut chosen = now.is_some();
        let combo = combo.close_behavior(PopupCloseBehavior::CloseOnClickOutside).show_ui(ui, |ui| {
            if self.filter.0 != *name {
                self.filter = (name.clone(), String::new());
            }
            if list.len() > 12 {
                let field = TextEdit::singleline(&mut self.filter.1).hint_text("Filter").desired_width(f32::INFINITY);
                let r = ui.add(field);
                if ui.memory(|m| m.focused().is_none()) {
                    r.request_focus();
                }
            }
            let needle = self.filter.1.to_lowercase();
            for entry in list.iter().filter(|e| e.to_lowercase().contains(&needle)) {
                if ui.selectable_label(now.as_ref() == Some(entry), entry).clicked() {
                    self.values.insert(name.clone(), entry.clone());
                    chosen = true;
                    ui.close();
                }
            }
        });
        if combo.inner.is_none() && self.filter.0 == *name {
            self.filter = Default::default();
        }
        chosen
    }

    fn until(&self) -> Result<Option<i64>, ()> {
        let near = self.zone.local(source::now());
        match self.until.trim() {
            "" => Ok(None),
            text => zone::read(text, near, true, self.zone).map(Some).ok_or(()),
        }
    }

    pub fn show(&mut self, ui: &mut Ui, theme: &Theme, open: Button) -> Option<Answer> {
        ui.set_width(400.0);
        ui.label(RichText::new(&self.name).font(crate::theme::semibold(16.0)).color(theme.text));
        ui.add_space(10.0);
        let mut chosen = true;
        egui::Grid::new("source").num_columns(2).min_col_width(90.0).spacing(vec2(14.0, 8.0)).show(ui, |ui| {
            for name in self.wanted.clone() {
                ui.label(capital(&name));
                // Taken over at the end, or every key would ask the server for its lists.
                let id = Id::unique(("secret", &name));
                let now = self.secrets.get(&name).cloned().unwrap_or_default();
                let mut text = ui.data(|d| d.get_temp::<String>(id)).unwrap_or(now);
                let field = TextEdit::singleline(&mut text)
                    .align(egui::Align2::LEFT_CENTER)
                    .id(id)
                    .password(true)
                    .margin(vec2(8.0, 4.0));
                let r = ui.add(field.desired_width(FIELD)).on_hover_text("Kept on this computer, for this server only");
                if !std::mem::replace(&mut self.begun, true) {
                    r.request_focus();
                }
                if r.changed() {
                    ui.data_mut(|d| d.insert_temp(id, text.clone()));
                }
                if r.lost_focus() {
                    ui.data_mut(|d| d.remove::<String>(id));
                    self.secrets.insert(name, text.trim().to_owned());
                }
                ui.end_row();
            }
            for name in self.order.clone() {
                ui.label(capital(&name));
                chosen &= self.choice(ui, theme, &name);
                ui.end_row();
            }
            ui.label(if self.zone == Zone::Local {
                "Until".into()
            } else {
                format!("Until ({})", zone_name(self.zone))
            });
            let wrong = self.until().is_err();
            let field = TextEdit::singleline(&mut self.until)
                .align(egui::Align2::LEFT_CENTER)
                .margin(vec2(8.0, 4.0))
                .desired_width(FIELD);
            let hint = if self.source.latest.is_some() { "the latest data" } else { "now" };
            ui.add(field.hint_text(hint).text_color_opt(wrong.then_some(theme.error())))
                .on_hover_text("Such as 2025-03-14 or 2025-03-14 18:00. Earlier data loads when you move there.");
            ui.end_row();
        });
        ui.add_space(14.0);
        let there = |all: &Values, name: &String| all.get(name).is_some_and(|v| !v.is_empty());
        let complete = chosen && self.wanted.iter().all(|n| there(&self.secrets, n)) && self.until().is_ok();
        let mut answer = None;
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let enter = complete && ui.input(|i| i.key_pressed(Key::Enter));
            if ui.add_enabled(complete, open).clicked() || enter {
                answer = Some(Answer::Open(self.request(self.until().ok().flatten())));
            }
            if ui.add(Button::new("Cancel").min_size(vec2(72.0, 28.0))).clicked() {
                answer = Some(Answer::Cancel);
            }
        });
        answer
    }

    /// Remembers what the user typed. Call this before the request.
    pub fn keep_secrets(&self) -> std::io::Result<()> {
        if self.wanted.is_empty() { Ok(()) } else { source::keep_secrets(&self.source, self.secrets.clone()) }
    }
}
