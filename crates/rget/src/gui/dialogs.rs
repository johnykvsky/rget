//! Dialogs: Add download, Add batch, Settings, Remove.

use std::collections::HashMap;

use egui::{RichText, ThemePreference, Ui};
use egui_phosphor::regular as icon;
use rget_core::Checksum;
use rget_core::ipc::{Request, Selection};
use rget_core::model::{Id, NewDownload, Options, Settings};
use rget_core::urls;

use super::logic::{expand_folder, parse_headers};

/// What a dialog wants after this frame.
pub enum Outcome {
    Open,
    Close,
    Send(Request),
}

fn error_line(ui: &mut Ui, error: &Option<String>) {
    if let Some(e) = error {
        ui.colored_label(
            ui.visuals().error_fg_color,
            format!("{} {e}", icon::WARNING_CIRCLE),
        );
    }
}

fn buttons(ui: &mut Ui, ok_label: &str, ok_enabled: bool) -> (bool, bool) {
    let mut ok = false;
    let mut cancel = false;
    ui.horizontal(|ui| {
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let ok_button = egui::Button::new(RichText::new(ok_label).strong());
            ok = ui.add_enabled(ok_enabled, ok_button).clicked();
            cancel = ui.button("Cancel").clicked();
        });
    });
    let esc = ui.input(|i| i.key_pressed(egui::Key::Escape));
    (ok, cancel || esc)
}

/// Enter was pressed just now. Not when it is held: it may have opened the dialog.
fn enter_pressed(ui: &Ui) -> bool {
    ui.input(|i| {
        i.events.iter().any(|e| {
            matches!(
                e,
                egui::Event::Key {
                    key: egui::Key::Enter,
                    pressed: true,
                    repeat: false,
                    modifiers,
                    ..
                } if !modifiers.shift
            )
        })
    })
}

// ---------------------------------------------------------------- Add

pub struct AddDialog {
    url: String,
    folder: String,
    file_name: String,
    connections: u32,
    paused: bool,
    referer: String,
    user_agent: String,
    cookie: String,
    headers: String,
    checksum: String,
    error: Option<String>,
    focus: bool,
}

impl AddDialog {
    pub fn new(url: String, settings: Option<&Settings>) -> Self {
        let s = settings.cloned().unwrap_or_default();
        AddDialog {
            url,
            folder: s.download_dir.display().to_string(),
            file_name: String::new(),
            connections: s.connections,
            paused: false,
            referer: String::new(),
            user_agent: String::new(),
            cookie: String::new(),
            headers: String::new(),
            checksum: String::new(),
            error: None,
            focus: true,
        }
    }

    pub fn ui(&mut self, ui: &mut Ui) -> Outcome {
        ui.heading(format!("{} New download", icon::DOWNLOAD_SIMPLE));
        ui.add_space(6.0);
        egui::Grid::new("add_grid")
            .num_columns(2)
            .spacing([10.0, 8.0])
            .show(ui, |ui| {
                ui.label("URL");
                let r = ui.add(
                    egui::TextEdit::singleline(&mut self.url)
                        .desired_width(420.0)
                        .hint_text("https://…"),
                );
                if self.focus {
                    r.request_focus();
                    self.focus = false;
                }
                ui.end_row();
                ui.label("Folder");
                ui.add(egui::TextEdit::singleline(&mut self.folder).desired_width(420.0));
                ui.end_row();
                ui.label("File name");
                ui.add(
                    egui::TextEdit::singleline(&mut self.file_name)
                        .desired_width(420.0)
                        .hint_text("automatic"),
                );
                ui.end_row();
                ui.label("Connections");
                ui.add(egui::Slider::new(&mut self.connections, 1..=16));
                ui.end_row();
            });
        // Enter on a checkbox or on "Advanced" switches that, and starts a new line in the
        // headers box; elsewhere it adds the download.
        let mut used = ui
            .checkbox(&mut self.paused, "Add paused (start it later)")
            .clicked();
        let mut in_headers = false;
        let advanced = egui::CollapsingHeader::new("Advanced")
            .default_open(!self.headers.is_empty())
            .show(ui, |ui| {
                egui::Grid::new("add_adv")
                    .num_columns(2)
                    .spacing([10.0, 6.0])
                    .show(ui, |ui| {
                        ui.label("Checksum");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.checksum)
                                .desired_width(360.0)
                                .hint_text("sha256=… (or sha1=, md5=)"),
                        );
                        ui.end_row();
                        ui.label("Referer");
                        ui.add(egui::TextEdit::singleline(&mut self.referer).desired_width(360.0));
                        ui.end_row();
                        ui.label("User agent");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.user_agent).desired_width(360.0),
                        );
                        ui.end_row();
                        ui.label("Cookie");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.cookie)
                                .desired_width(360.0)
                                .hint_text("name=value; other=value"),
                        );
                        ui.end_row();
                        ui.label("Headers");
                        in_headers = ui
                            .add(
                                egui::TextEdit::multiline(&mut self.headers)
                                    .id(egui::Id::unique("add_headers"))
                                    .desired_width(360.0)
                                    .desired_rows(2)
                                    .hint_text("Name: value (one per line)"),
                            )
                            .has_focus();
                        ui.end_row();
                    });
            });
        used |= advanced.header_response.clicked();
        error_line(ui, &self.error);
        ui.separator();
        let enter = !in_headers && !used && enter_pressed(ui);
        let (ok, cancel) = buttons(ui, "Add", !self.url.trim().is_empty());
        if cancel {
            return Outcome::Close;
        }
        if ok || (enter && !self.url.trim().is_empty()) {
            match self.build() {
                Ok(req) => return Outcome::Send(req),
                Err(e) => self.error = Some(e),
            }
        }
        Outcome::Open
    }

    fn build(&self) -> Result<Request, String> {
        let url = self.url.trim().to_string();
        if !urls::is_url(&url) {
            return Err("enter one http:// or https:// URL".into());
        }
        let checksum = match self.checksum.trim() {
            "" => None,
            c => Some(c.parse::<Checksum>()?),
        };
        let opt = |s: &str| Some(s.trim().to_string()).filter(|s| !s.is_empty());
        let item = NewDownload {
            url,
            dir: Some(expand_folder(&self.folder)?),
            file_name: opt(&self.file_name),
            options: Options {
                referer: opt(&self.referer),
                user_agent: opt(&self.user_agent),
                cookie: opt(&self.cookie),
                headers: parse_headers(&self.headers)?,
                checksum,
                connections: Some(self.connections),
            },
        };
        Ok(Request::Add {
            items: vec![item],
            force: false,
            paused: self.paused,
        })
    }
}

// ---------------------------------------------------------------- Batch

pub struct BatchDialog {
    text: String,
    parsed_from: String,
    filter: String,
    /// Found URLs and whether each is ticked.
    urls: Vec<(String, bool)>,
    folder: String,
    paused: bool,
    error: Option<String>,
}

impl BatchDialog {
    pub fn new(text: String, settings: Option<&Settings>) -> Self {
        let s = settings.cloned().unwrap_or_default();
        let mut d = BatchDialog {
            text,
            parsed_from: String::new(),
            filter: String::new(),
            urls: Vec::new(),
            folder: s.download_dir.display().to_string(),
            paused: false,
            error: None,
        };
        d.reparse();
        d
    }

    /// Re-extracts URLs when the text changed, keeping existing ticks.
    fn reparse(&mut self) {
        if self.parsed_from == self.text {
            return;
        }
        let old: HashMap<String, bool> = std::mem::take(&mut self.urls).into_iter().collect();
        self.urls = urls::extract(&self.text)
            .into_iter()
            .map(|u| {
                let ticked = old.get(&u).copied().unwrap_or(true);
                (u, ticked)
            })
            .collect();
        self.parsed_from = self.text.clone();
    }

    fn visible(&self) -> Vec<usize> {
        let f = self.filter.to_lowercase();
        (0..self.urls.len())
            .filter(|&i| self.urls[i].0.to_lowercase().contains(&f))
            .collect()
    }

    pub fn ui(&mut self, ui: &mut Ui) -> Outcome {
        ui.heading(format!("{} Add many links", icon::LIST_PLUS));
        ui.label(
            "Paste text with links: a web page, a message, a list. Every http/https link is found.",
        );
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            if ui
                .button(format!("{} Paste from clipboard", icon::CLIPBOARD_TEXT))
                .clicked()
            {
                match read_clipboard() {
                    Some(t) => self.text = t,
                    None => self.error = Some("the clipboard holds no text".into()),
                }
            }
            if ui.button(format!("{} Clear", icon::ERASER)).clicked() {
                self.text.clear();
            }
        });
        egui::ScrollArea::vertical()
            .id_salt("batch_text")
            .max_height(110.0)
            .show(ui, |ui| {
                ui.add(
                    egui::TextEdit::multiline(&mut self.text)
                        .desired_width(f32::INFINITY)
                        .desired_rows(5)
                        .code_editor(),
                );
            });
        self.reparse();

        ui.add_space(6.0);
        let visible = self.visible();
        let ticked = self.urls.iter().filter(|(_, t)| *t).count();
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!(
                    "{} links found, {ticked} selected",
                    self.urls.len()
                ))
                .strong(),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("None").clicked() {
                    visible.iter().for_each(|&i| self.urls[i].1 = false);
                }
                if ui.small_button("All").clicked() {
                    visible.iter().for_each(|&i| self.urls[i].1 = true);
                }
                ui.add(
                    egui::TextEdit::singleline(&mut self.filter)
                        .desired_width(140.0)
                        .hint_text(format!("{} filter, e.g. .iso", icon::FUNNEL)),
                );
            });
        });
        egui::Frame::group(ui.style()).show(ui, |ui| {
            egui::ScrollArea::vertical()
                .id_salt("batch_list")
                .max_height(200.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    if visible.is_empty() {
                        ui.weak("No links yet.");
                    }
                    for &i in &visible {
                        let (url, ticked) = &mut self.urls[i];
                        ui.checkbox(ticked, url.as_str());
                    }
                });
        });

        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label("Folder");
            ui.add(egui::TextEdit::singleline(&mut self.folder).desired_width(360.0));
            ui.checkbox(&mut self.paused, "Add paused");
        });
        error_line(ui, &self.error);
        ui.separator();
        let (ok, cancel) = buttons(ui, &format!("Add {ticked}"), ticked > 0);
        if cancel {
            return Outcome::Close;
        }
        if ok {
            match expand_folder(&self.folder) {
                Ok(dir) => {
                    let items = self
                        .urls
                        .iter()
                        .filter(|(_, t)| *t)
                        .map(|(u, _)| NewDownload {
                            url: u.clone(),
                            dir: Some(dir.clone()),
                            file_name: None,
                            options: Options::default(),
                        })
                        .collect();
                    return Outcome::Send(Request::Add {
                        items,
                        force: false,
                        paused: self.paused,
                    });
                }
                Err(e) => self.error = Some(e),
            }
        }
        Outcome::Open
    }
}

pub fn read_clipboard() -> Option<String> {
    arboard::Clipboard::new()
        .ok()?
        .get_text()
        .ok()
        .filter(|t| !t.trim().is_empty())
}

// ---------------------------------------------------------------- Settings

pub struct SettingsDialog {
    original: Settings,
    folder: String,
    max_active: u32,
    connections: u32,
    retries: u32,
    notifications: bool,
    tray: bool,
    autostart_was: bool,
    autostart: bool,
    minimize_to_tray: bool,
    theme: ThemePreference,
    error: Option<String>,
}

/// What Save in the Settings dialog changes.
pub struct SavedSettings {
    /// For the background service.
    pub requests: Vec<Request>,
    /// Window preferences.
    pub minimize_to_tray: bool,
    pub theme: ThemePreference,
    /// Start at login, if changed.
    pub autostart: Option<bool>,
}

impl SettingsDialog {
    pub fn new(s: &Settings, minimize_to_tray: bool, theme: ThemePreference) -> Self {
        let autostart = crate::autostart::is_enabled();
        SettingsDialog {
            original: s.clone(),
            folder: s.download_dir.display().to_string(),
            max_active: s.max_active,
            connections: s.connections,
            retries: s.retries,
            notifications: s.notifications,
            tray: s.tray,
            autostart_was: autostart,
            autostart,
            minimize_to_tray,
            theme,
            error: None,
        }
    }

    /// `Err` on cancel; `Ok(Some)` when saved.
    pub fn ui(&mut self, ui: &mut Ui) -> Result<Option<SavedSettings>, ()> {
        ui.heading(format!("{} Settings", icon::GEAR));
        ui.add_space(6.0);
        // Enter on a checkbox switches it; elsewhere it saves.
        let mut used = false;
        egui::Grid::new("settings_grid")
            .num_columns(2)
            .spacing([12.0, 10.0])
            .show(ui, |ui| {
                ui.label("Download folder");
                ui.add(egui::TextEdit::singleline(&mut self.folder).desired_width(320.0));
                ui.end_row();
                ui.label("Downloads at once");
                ui.add(egui::Slider::new(&mut self.max_active, 1..=20));
                ui.end_row();
                ui.label("Connections per download");
                ui.add(egui::Slider::new(&mut self.connections, 1..=16));
                ui.end_row();
                ui.label("Retries before failing");
                ui.add(egui::Slider::new(
                    &mut self.retries,
                    0..=self.original.retries.max(100),
                ));
                ui.end_row();
                ui.label("Notifications");
                used |= ui
                    .checkbox(
                        &mut self.notifications,
                        "Tell me when downloads finish or fail",
                    )
                    .clicked();
                ui.end_row();
                ui.label("Theme");
                ui.horizontal(|ui| {
                    for (theme, name) in [
                        (ThemePreference::System, "Auto"),
                        (ThemePreference::Light, "Light"),
                        (ThemePreference::Dark, "Dark"),
                    ] {
                        used |= ui.selectable_value(&mut self.theme, theme, name).clicked();
                    }
                });
                ui.end_row();
                ui.label("Tray");
                ui.vertical(|ui| {
                    used |= ui
                        .checkbox(&mut self.tray, "Show an icon in the system tray")
                        .clicked();
                    used |= ui
                        .add_enabled(
                            self.tray,
                            egui::Checkbox::new(
                                &mut self.minimize_to_tray,
                                "Minimising the window hides it in the tray",
                            ),
                        )
                        .clicked();
                });
                ui.end_row();
                ui.label("Login");
                used |= ui
                    .checkbox(
                        &mut self.autostart,
                        "Start rget when I log in (in the tray, downloads continue)",
                    )
                    .clicked();
                ui.end_row();
            });
        error_line(ui, &self.error);
        ui.separator();
        let (ok, cancel) = buttons(ui, "Save", true);
        if cancel {
            return Err(());
        }
        if !ok && (used || !enter_pressed(ui)) {
            return Ok(None);
        }
        let dir = match expand_folder(&self.folder) {
            Ok(d) => d,
            Err(e) => {
                self.error = Some(e);
                return Ok(None);
            }
        };
        let o = &self.original;
        let mut requests = Vec::new();
        let mut set = |key: &str, changed: bool, value: String| {
            if changed {
                requests.push(Request::SetConfig {
                    key: key.into(),
                    value,
                });
            }
        };
        let on_off = |b: bool| (if b { "on" } else { "off" }).to_string();
        set(
            "download-dir",
            dir != o.download_dir,
            dir.display().to_string(),
        );
        set(
            "max-active",
            self.max_active != o.max_active,
            self.max_active.to_string(),
        );
        set(
            "connections",
            self.connections != o.connections,
            self.connections.to_string(),
        );
        set(
            "retries",
            self.retries != o.retries,
            self.retries.to_string(),
        );
        set(
            "notifications",
            self.notifications != o.notifications,
            on_off(self.notifications),
        );
        set("tray", self.tray != o.tray, on_off(self.tray));
        Ok(Some(SavedSettings {
            requests,
            minimize_to_tray: self.minimize_to_tray,
            theme: self.theme,
            autostart: (self.autostart != self.autostart_was).then_some(self.autostart),
        }))
    }
}

// ---------------------------------------------------------------- Remove

pub struct RemoveDialog {
    ids: Vec<Id>,
    names: Vec<String>,
    delete_files: bool,
}

impl RemoveDialog {
    pub fn new(ids: Vec<Id>, names: Vec<String>, delete_files: bool) -> Self {
        RemoveDialog {
            ids,
            names,
            delete_files,
        }
    }

    pub fn ui(&mut self, ui: &mut Ui) -> Outcome {
        let n = self.ids.len();
        ui.heading(format!(
            "{} Remove {}?",
            icon::TRASH,
            if n == 1 {
                "this download".to_string()
            } else {
                format!("{n} downloads")
            }
        ));
        ui.add_space(4.0);
        for name in self.names.iter().take(8) {
            ui.label(format!("• {name}"));
        }
        if n > 8 {
            ui.weak(format!("and {} more", n - 8));
        }
        ui.add_space(6.0);
        let used = ui
            .checkbox(
                &mut self.delete_files,
                "Also delete the downloaded files (and partial data)",
            )
            .clicked();
        if self.delete_files {
            ui.colored_label(
                ui.visuals().warn_fg_color,
                "Files will be deleted from disk.",
            );
        }
        ui.separator();
        let (ok, cancel) = buttons(ui, "Remove", true);
        if cancel {
            Outcome::Close
        } else if ok || (!used && enter_pressed(ui)) {
            Outcome::Send(Request::Remove {
                ids: Selection::Ids(self.ids.clone()),
                delete_files: self.delete_files,
            })
        } else {
            Outcome::Open
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Draws the dialog for one frame with the given input.
    fn frame(ctx: &egui::Context, d: &mut AddDialog, events: Vec<egui::Event>) -> Outcome {
        let mut out = Outcome::Open;
        let input = egui::RawInput {
            events,
            ..Default::default()
        };
        let mut full = ctx.run_ui(input, |ui| out = d.ui(ui));
        full.textures_delta.clear(); // nothing is painted here
        out
    }

    fn enter() -> egui::Event {
        egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }
    }

    #[test]
    fn enter_adds_the_download() {
        let ctx = egui::Context::default();
        let mut d = AddDialog::new("https://a.com/it's.zip".into(), None);
        frame(&ctx, &mut d, vec![]);
        assert!(matches!(
            frame(&ctx, &mut d, vec![enter()]),
            Outcome::Send(Request::Add { .. })
        ));
    }

    fn tab(ctx: &egui::Context, mut ui: impl FnMut(&mut Ui), times: usize) {
        for pressed in [true, false].repeat(times) {
            let mut tab = enter();
            if let egui::Event::Key {
                key, pressed: p, ..
            } = &mut tab
            {
                (*key, *p) = (egui::Key::Tab, pressed);
            }
            let input = egui::RawInput {
                events: vec![tab],
                ..Default::default()
            };
            let mut full = ctx.run_ui(input, &mut ui);
            full.textures_delta.clear();
        }
    }

    #[test]
    fn enter_on_a_checkbox_does_not_add() {
        let ctx = egui::Context::default();
        let mut d = AddDialog::new("https://a.com/x".into(), None);
        frame(&ctx, &mut d, vec![]);
        // Folder, name, slider and its number, checkbox.
        tab(&ctx, |ui| drop(d.ui(ui)), 5);
        assert!(matches!(frame(&ctx, &mut d, vec![enter()]), Outcome::Open));
        assert!(d.paused);
    }

    #[test]
    fn enter_saves_the_settings() {
        let ctx = egui::Context::default();
        let settings = Settings {
            retries: 1000,
            ..Default::default()
        };
        let mut d = SettingsDialog::new(&settings, true, ThemePreference::Dark);
        let mut show = |events| {
            let mut saved = None;
            let input = egui::RawInput {
                events,
                ..Default::default()
            };
            let mut full = ctx.run_ui(input, |ui| saved = d.ui(ui).unwrap());
            full.textures_delta.clear();
            saved
        };
        assert!(show(vec![]).is_none());
        let saved = show(vec![enter()]).unwrap();
        assert!(saved.requests.is_empty(), "{:?}", saved.requests);
        assert_eq!(saved.theme, ThemePreference::Dark);
    }

    #[test]
    fn enter_in_headers_starts_a_new_line() {
        let ctx = egui::Context::default();
        let mut d = AddDialog::new("https://a.com/x".into(), None);
        d.headers = "A: 1".into();
        frame(&ctx, &mut d, vec![]);
        ctx.memory_mut(|m| m.request_focus(egui::Id::unique("add_headers")));
        frame(&ctx, &mut d, vec![]);
        assert!(matches!(frame(&ctx, &mut d, vec![enter()]), Outcome::Open));
        assert!(d.headers.contains('\n'), "{:?}", d.headers);
    }
}
