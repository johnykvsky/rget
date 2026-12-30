//! The main window.

use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use egui::epaint::text::{FallbackRequest, FontProvider};
use egui::{
    Align, Color32, Key, KeyboardShortcut, Layout, Modifiers, RichText, Sense, ThemePreference, Ui,
};
use egui_extras::{Column, TableBuilder};
use egui_phosphor::regular as icon;
use rget_core::ipc::{Request, Selection as Ids};
use rget_core::model::{Download, Id, State, now_unix};
use rget_core::urls;

use super::backend::{Backend, Snapshot};
use super::dialogs::{
    AddDialog, BatchDialog, Outcome, RemoveDialog, SettingsDialog, read_clipboard,
};
use super::logic::{Filter, Selection, read_dropped, title};
use super::system_theme::System;
use crate::fmt::{hms, human};

const NEW: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::N);
const BATCH: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::B);
const SELECT_ALL: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::A);
const QUIT: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::Q);
const SETTINGS: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::Comma);

/// Progress and icon colours. Fixed, not from the theme: the theme's selection colour is
/// also the selected row's background, and the bar would vanish into it.
const RUNNING_BLUE: Color32 = Color32::from_rgb(0x3d, 0x8b, 0xfd);
const DONE_GREEN: Color32 = Color32::from_rgb(0x2e, 0xa0, 0x43);

/// How long a status-bar message stays.
const MESSAGE_TIME: Duration = Duration::from_secs(6);

enum Dialog {
    Add(AddDialog),
    Batch(BatchDialog),
    Settings(SettingsDialog),
    Remove(RemoveDialog),
    About,
}

/// What the user asked for this frame; applied after drawing.
enum Action {
    Send(Request),
    Open(Dialog),
    OpenFile(Id),
    OpenFolder(Id),
    CopyUrl(Id),
    Remove {
        delete_files: bool,
    },
    Paste(String),
    Quit,
    /// Esc: to the tray if minimising goes there, otherwise an ordinary minimise.
    Hide,
    StopService,
}

pub struct App {
    backend: Backend,
    snap: Snapshot,
    filter: Filter,
    details: bool,
    selection: Selection,
    /// Row to scroll to in this frame, after an arrow key.
    scroll_to: Option<usize>,
    dialog: Option<Dialog>,
    /// A menu was open at the end of the last frame: Esc then closes it, not the window.
    menu_open: bool,
    message: Option<(String, Instant)>,
    title: String,
    /// Close the window when it is minimised, if the tray icon can bring it back.
    minimize_to_tray: bool,
    theme: ThemePreference,
    /// Present once the theme was "system". Its thread runs until the window closes.
    system: Option<System>,
}

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(default)]
struct Saved {
    filter: Filter,
    details: bool,
    minimize_to_tray: bool,
    theme: ThemePreference,
}

impl Default for Saved {
    fn default() -> Self {
        Saved {
            filter: Filter::All,
            details: true,
            minimize_to_tray: true,
            theme: ThemePreference::System,
        }
    }
}

impl App {
    pub fn new(
        cc: &eframe::CreationContext<'_>,
        instance: std::os::unix::net::UnixListener,
    ) -> App {
        let mut fonts = egui::FontDefinitions::default();
        egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);
        cc.egui_ctx.set_fonts(fonts);
        cc.egui_ctx.add_font_provider(system_fonts());
        let saved = cc
            .storage
            .and_then(|s| eframe::get_value::<Saved>(s, "rget"))
            .unwrap_or_default();
        let mut app = App {
            backend: Backend::start(cc.egui_ctx.clone(), instance),
            theme: saved.theme,
            system: None,
            minimize_to_tray: saved.minimize_to_tray,
            snap: Snapshot::default(),
            filter: saved.filter,
            details: saved.details,
            selection: Selection::default(),
            scroll_to: None,
            dialog: None,
            menu_open: false,
            message: None,
            title: String::new(),
        };
        app.apply_theme(&cc.egui_ctx);
        app
    }

    /// egui is not told the theme of the desktop on Linux.
    fn apply_theme(&mut self, ctx: &egui::Context) {
        let mut theme = self.theme;
        if theme == ThemePreference::System {
            let system = self.system.get_or_insert_with(|| System::follow(ctx));
            theme = system.theme().map_or(theme, Into::into);
        }
        if ctx.options(|o| o.theme_preference) != theme {
            ctx.set_theme(theme);
        }
    }

    fn visible(&self) -> Vec<&Download> {
        self.snap
            .downloads
            .iter()
            .filter(|d| self.filter.matches(d))
            .collect()
    }

    fn selected(&self) -> Vec<&Download> {
        self.snap
            .downloads
            .iter()
            .filter(|d| self.selection.contains(d.id))
            .collect()
    }

    fn get(&self, id: Id) -> Option<&Download> {
        self.snap.downloads.iter().find(|d| d.id == id)
    }

    fn say(&mut self, m: impl Into<String>) {
        self.message = Some((m.into(), Instant::now()));
    }

    // ------------------------------------------------------------ chrome

    fn menu_bar(&self, ui: &mut Ui, acts: &mut Vec<Action>, details: &mut bool) {
        let sel = self.selected();
        let can_start = sel
            .iter()
            .any(|d| matches!(d.state, State::Paused | State::Failed));
        let can_pause = sel
            .iter()
            .any(|d| matches!(d.state, State::Queued | State::Running));
        let single = self.selection.single();
        let single_done = single
            .and_then(|id| self.get(id))
            .is_some_and(|d| d.state == State::Done);
        let ctx = ui.ctx().clone();
        egui::MenuBar::new().ui(ui, |ui| {
            ui.menu_button("File", |ui| {
                if ui
                    .add(
                        egui::Button::new(format!("{} New download…", icon::PLUS))
                            .shortcut_text(ctx.format_shortcut(&NEW)),
                    )
                    .clicked()
                {
                    acts.push(Action::Open(Dialog::Add(AddDialog::new(
                        String::new(),
                        self.snap.settings.as_ref(),
                    ))));
                }
                if ui
                    .add(
                        egui::Button::new(format!("{} Add many links…", icon::LIST_PLUS))
                            .shortcut_text(ctx.format_shortcut(&BATCH)),
                    )
                    .clicked()
                {
                    acts.push(Action::Open(Dialog::Batch(BatchDialog::new(
                        String::new(),
                        self.snap.settings.as_ref(),
                    ))));
                }
                if ui
                    .button(format!("{} Add links from clipboard", icon::CLIPBOARD_TEXT))
                    .clicked()
                {
                    acts.push(Action::Paste(read_clipboard().unwrap_or_default()));
                }
                ui.separator();
                if ui
                    .add(
                        egui::Button::new(format!("{} Settings…", icon::GEAR))
                            .shortcut_text(ctx.format_shortcut(&SETTINGS)),
                    )
                    .clicked()
                    && let Some(s) = &self.snap.settings
                {
                    acts.push(Action::Open(Dialog::Settings(SettingsDialog::new(
                        s,
                        self.minimize_to_tray,
                        self.theme,
                    ))));
                }
                ui.separator();
                if ui
                    .add(
                        egui::Button::new(if crate::instance::tray_available() {
                            format!("{} Close to tray", icon::X)
                        } else {
                            format!("{} Close window", icon::X)
                        })
                        .shortcut_text(ctx.format_shortcut(&QUIT)),
                    )
                    .on_hover_text("Downloads continue in the background")
                    .clicked()
                {
                    acts.push(Action::Quit);
                }
                if ui
                    .button(format!("{} Quit and stop all downloads", icon::POWER))
                    .clicked()
                {
                    acts.push(Action::StopService);
                }
            });
            ui.menu_button("Download", |ui| {
                if ui
                    .add_enabled(
                        can_start,
                        egui::Button::new(format!("{} Start", icon::PLAY)),
                    )
                    .clicked()
                {
                    acts.push(Action::Send(Request::Resume {
                        ids: Ids::Ids(self.selection.ids()),
                    }));
                }
                if ui
                    .add_enabled(
                        can_pause,
                        egui::Button::new(format!("{} Pause", icon::PAUSE)),
                    )
                    .clicked()
                {
                    acts.push(Action::Send(Request::Pause {
                        ids: Ids::Ids(self.selection.ids()),
                    }));
                }
                if ui
                    .add_enabled(
                        !sel.is_empty(),
                        egui::Button::new(format!("{} Remove…", icon::TRASH)).shortcut_text("Del"),
                    )
                    .clicked()
                {
                    acts.push(Action::Remove {
                        delete_files: false,
                    });
                }
                ui.separator();
                if ui
                    .add_enabled(
                        single_done,
                        egui::Button::new(format!("{} Open file", icon::FILE)),
                    )
                    .clicked()
                {
                    acts.push(Action::OpenFile(single.expect("single")));
                }
                if ui
                    .add_enabled(
                        single.is_some(),
                        egui::Button::new(format!("{} Open folder", icon::FOLDER_OPEN)),
                    )
                    .clicked()
                {
                    acts.push(Action::OpenFolder(single.expect("single")));
                }
                if ui
                    .add_enabled(
                        single.is_some(),
                        egui::Button::new(format!("{} Copy URL", icon::COPY)),
                    )
                    .clicked()
                {
                    acts.push(Action::CopyUrl(single.expect("single")));
                }
                ui.separator();
                if ui
                    .button(format!("{} Start all", icon::PLAY_CIRCLE))
                    .clicked()
                {
                    acts.push(Action::Send(Request::Resume { ids: Ids::All }));
                }
                if ui
                    .button(format!("{} Pause all", icon::PAUSE_CIRCLE))
                    .clicked()
                {
                    acts.push(Action::Send(Request::Pause { ids: Ids::All }));
                }
                if ui
                    .button(format!("{} Clear finished from list", icon::BROOM))
                    .clicked()
                {
                    acts.push(Action::Send(Request::Clean));
                }
            });
            ui.menu_button("View", |ui| {
                ui.checkbox(details, "Details panel");
            });
            ui.menu_button("Help", |ui| {
                if ui.button(format!("{} About rget", icon::INFO)).clicked() {
                    acts.push(Action::Open(Dialog::About));
                }
            });
        });
    }

    fn toolbar(&self, ui: &mut Ui, acts: &mut Vec<Action>) {
        let sel = self.selected();
        let can_start = sel
            .iter()
            .any(|d| matches!(d.state, State::Paused | State::Failed));
        let can_pause = sel
            .iter()
            .any(|d| matches!(d.state, State::Queued | State::Running));
        let single = self.selection.single();
        let big = |s: &str| RichText::new(s).size(22.0);
        ui.horizontal(|ui| {
            ui.spacing_mut().button_padding = egui::vec2(8.0, 4.0);
            if ui
                .button(big(icon::PLUS))
                .on_hover_text("New download (Ctrl+N)")
                .clicked()
            {
                acts.push(Action::Open(Dialog::Add(AddDialog::new(
                    String::new(),
                    self.snap.settings.as_ref(),
                ))));
            }
            if ui
                .button(big(icon::LIST_PLUS))
                .on_hover_text("Add many links (Ctrl+B)")
                .clicked()
            {
                acts.push(Action::Open(Dialog::Batch(BatchDialog::new(
                    String::new(),
                    self.snap.settings.as_ref(),
                ))));
            }
            ui.separator();
            if ui
                .add_enabled(can_start, egui::Button::new(big(icon::PLAY)))
                .on_hover_text("Start")
                .on_disabled_hover_text("Start (select paused or failed downloads)")
                .clicked()
            {
                acts.push(Action::Send(Request::Resume {
                    ids: Ids::Ids(self.selection.ids()),
                }));
            }
            if ui
                .add_enabled(can_pause, egui::Button::new(big(icon::PAUSE)))
                .on_hover_text("Pause")
                .on_disabled_hover_text("Pause (select running or queued downloads)")
                .clicked()
            {
                acts.push(Action::Send(Request::Pause {
                    ids: Ids::Ids(self.selection.ids()),
                }));
            }
            if ui
                .add_enabled(!sel.is_empty(), egui::Button::new(big(icon::TRASH)))
                .on_hover_text("Remove (Del)")
                .clicked()
            {
                acts.push(Action::Remove {
                    delete_files: false,
                });
            }
            ui.separator();
            if ui
                .add_enabled(single.is_some(), egui::Button::new(big(icon::FOLDER_OPEN)))
                .on_hover_text("Open folder")
                .clicked()
            {
                acts.push(Action::OpenFolder(single.expect("single")));
            }
            ui.separator();
            if ui
                .button(big(icon::PLAY_CIRCLE))
                .on_hover_text("Start all")
                .clicked()
            {
                acts.push(Action::Send(Request::Resume { ids: Ids::All }));
            }
            if ui
                .button(big(icon::PAUSE_CIRCLE))
                .on_hover_text("Pause all")
                .clicked()
            {
                acts.push(Action::Send(Request::Pause { ids: Ids::All }));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add_enabled(
                        self.snap.settings.is_some(),
                        egui::Button::new(big(icon::GEAR)),
                    )
                    .on_hover_text("Settings")
                    .clicked()
                    && let Some(s) = &self.snap.settings
                {
                    acts.push(Action::Open(Dialog::Settings(SettingsDialog::new(
                        s,
                        self.minimize_to_tray,
                        self.theme,
                    ))));
                }
            });
        });
    }

    fn sidebar(&mut self, ui: &mut Ui) {
        ui.add_space(6.0);
        for f in Filter::ALL {
            let n = f.count(&self.snap.downloads);
            let ic = match f {
                Filter::All => icon::LIST,
                Filter::Active => icon::ARROW_CIRCLE_DOWN,
                Filter::Queued => icon::CLOCK,
                Filter::Paused => icon::PAUSE_CIRCLE,
                Filter::Done => icon::CHECK_CIRCLE,
                Filter::Failed => icon::WARNING_CIRCLE,
            };
            let text = format!("{ic}  {}", f.label());
            let r = ui.add_sized(
                [ui.available_width(), 26.0],
                egui::Button::selectable(self.filter == f, text).right_text(n.to_string()),
            );
            if r.clicked() {
                self.filter = f;
            }
        }
    }

    fn status_bar(&self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            if self.snap.connected {
                let running: Vec<&Download> = self
                    .snap
                    .downloads
                    .iter()
                    .filter(|d| d.state == State::Running)
                    .collect();
                let speed: u64 = running.iter().map(|d| d.speed).sum();
                let max = self.snap.settings.as_ref().map_or(0, |s| s.max_active);
                ui.label(format!(
                    "{} {} of {max} running",
                    icon::ARROW_CIRCLE_DOWN,
                    running.len()
                ));
                ui.separator();
                ui.label(format!("{}/s", human(speed)));
            } else {
                ui.colored_label(
                    ui.visuals().warn_fg_color,
                    format!(
                        "{} {}",
                        icon::PLUGS,
                        self.snap
                            .problem
                            .as_deref()
                            .unwrap_or("connecting to the background service…")
                    ),
                );
            }
            if let Some((m, _)) = &self.message {
                ui.separator();
                ui.add(egui::Label::new(m).truncate()).on_hover_text(m);
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.weak(format!("rget {}", env!("CARGO_PKG_VERSION")));
            });
        });
    }

    // ------------------------------------------------------------ list

    fn table(&mut self, ui: &mut Ui, acts: &mut Vec<Action>) {
        let visible: Vec<Download> = self.visible().into_iter().cloned().collect();
        let ids: Vec<Id> = visible.iter().map(|d| d.id).collect();
        self.selection.retain_visible(&ids);

        if visible.is_empty() {
            ui.centered_and_justified(|ui| {
                let msg = if self.snap.downloads.is_empty() {
                    format!("{}\n\nNo downloads yet.\nClick {} or press Ctrl+N to add one, or Ctrl+V to paste links.", icon::DOWNLOAD_SIMPLE, icon::PLUS)
                } else {
                    format!("Nothing here. {} other download(s) in other lists.", self.snap.downloads.len())
                };
                ui.weak(msg);
            });
            return;
        }

        let mods = ui.input(|i| i.modifiers);
        // Labels would otherwise take the click for text selection and the row would not be selected.
        ui.style_mut().interaction.selectable_labels = false;
        let row_h = 24.0;
        let mut table = TableBuilder::new(ui);
        if let Some(row) = self.scroll_to.take() {
            table = table.scroll_to_row(row, None);
        }
        table
            .striped(true)
            .sense(Sense::click())
            .resizable(true)
            .cell_layout(Layout::left_to_right(Align::Center))
            .column(Column::exact(22.0))
            .column(Column::initial(320.0).at_least(160.0).clip(true))
            .column(Column::initial(160.0).at_least(80.0))
            .column(Column::initial(85.0).at_least(60.0))
            .column(Column::initial(90.0).at_least(60.0))
            .column(Column::remainder().at_least(50.0))
            .header(22.0, |mut h| {
                for t in ["", "Name", "Progress", "Size", "Speed", "Left"] {
                    h.col(|ui| {
                        ui.strong(t);
                    });
                }
            })
            .body(|body| {
                body.rows(row_h, visible.len(), |mut row| {
                    let d = &visible[row.index()];
                    row.set_selected(self.selection.contains(d.id));
                    row.col(|ui| {
                        let (ic, color) = state_icon(d, ui);
                        ui.label(RichText::new(ic).color(color).size(16.0))
                            .on_hover_text(state_text(d));
                    });
                    row.col(|ui| {
                        ui.add(egui::Label::new(d.display_name()).truncate())
                            .on_hover_text(&d.url);
                    });
                    row.col(|ui| {
                        let frac = d
                            .total
                            .filter(|&t| t > 0)
                            .map(|t| d.downloaded as f32 / t as f32);
                        let text = match (d.state, frac) {
                            (State::Done, _) => "Done".to_string(),
                            (State::Failed, _) => "Failed".to_string(),
                            (_, Some(f)) => format!("{:.1}%", f * 100.0),
                            _ if d.downloaded > 0 => human(d.downloaded),
                            _ => d
                                .note
                                .clone()
                                .unwrap_or_else(|| state_text(d).to_lowercase()),
                        };
                        let value = match d.state {
                            State::Done | State::Failed => 1.0,
                            _ => frac.unwrap_or(0.0),
                        };
                        let fill = match d.state {
                            State::Failed => ui.visuals().error_fg_color.gamma_multiply(0.45),
                            State::Done => DONE_GREEN.gamma_multiply(0.7),
                            State::Paused | State::Queued => {
                                ui.visuals().weak_text_color().gamma_multiply(0.6)
                            }
                            State::Running => RUNNING_BLUE,
                        };
                        // An empty bar would still draw a dot of fill colour.
                        let fill = if value > 0.0 {
                            fill
                        } else {
                            Color32::TRANSPARENT
                        };
                        let bar = egui::ProgressBar::new(value)
                            .text(text)
                            .desired_height(16.0)
                            .fill(fill);
                        ui.add(bar);
                    });
                    row.col(|ui| {
                        ui.label(d.total.map(human).unwrap_or_else(|| {
                            if d.downloaded > 0 {
                                human(d.downloaded)
                            } else {
                                "—".into()
                            }
                        }));
                    });
                    row.col(|ui| {
                        if d.state == State::Running {
                            ui.label(format!("{}/s", human(d.speed)));
                        } else if let Some(s) = d.average_speed() {
                            ui.weak(format!("{}/s", human(s)))
                                .on_hover_text("Average download speed");
                        }
                    });
                    row.col(|ui| {
                        if d.state == State::Running
                            && let Some(eta) = d.eta()
                        {
                            ui.label(hms(eta as f64));
                        }
                    });

                    let r = row.response();
                    if r.clicked() {
                        // Reached with Tab before: it would keep the keys from shortcuts().
                        r.surrender_focus();
                        self.selection.click(d.id, mods.command, mods.shift, &ids);
                    }
                    if r.double_clicked() {
                        acts.push(if d.state == State::Done {
                            Action::OpenFile(d.id)
                        } else {
                            Action::OpenFolder(d.id)
                        });
                    }
                    if r.secondary_clicked() {
                        self.selection.right_click(d.id);
                    }
                    r.context_menu(|ui| self.row_menu(ui, acts));
                });
            });
    }

    fn row_menu(&self, ui: &mut Ui, acts: &mut Vec<Action>) {
        let sel = self.selected();
        let single = self.selection.single();
        if sel
            .iter()
            .any(|d| matches!(d.state, State::Paused | State::Failed))
            && ui.button(format!("{} Start", icon::PLAY)).clicked()
        {
            acts.push(Action::Send(Request::Resume {
                ids: Ids::Ids(self.selection.ids()),
            }));
        }
        if sel
            .iter()
            .any(|d| matches!(d.state, State::Queued | State::Running))
            && ui.button(format!("{} Pause", icon::PAUSE)).clicked()
        {
            acts.push(Action::Send(Request::Pause {
                ids: Ids::Ids(self.selection.ids()),
            }));
        }
        if let Some(id) = single {
            ui.separator();
            if self.get(id).is_some_and(|d| d.state == State::Done)
                && ui.button(format!("{} Open file", icon::FILE)).clicked()
            {
                acts.push(Action::OpenFile(id));
            }
            if ui
                .button(format!("{} Open folder", icon::FOLDER_OPEN))
                .clicked()
            {
                acts.push(Action::OpenFolder(id));
            }
            if ui.button(format!("{} Copy URL", icon::COPY)).clicked() {
                acts.push(Action::CopyUrl(id));
            }
        }
        ui.separator();
        if ui.button(format!("{} Remove…", icon::TRASH)).clicked() {
            acts.push(Action::Remove {
                delete_files: false,
            });
        }
        if ui
            .button(format!("{} Remove and delete files…", icon::TRASH_SIMPLE))
            .clicked()
        {
            acts.push(Action::Remove { delete_files: true });
        }
    }

    fn details_panel(&self, ui: &mut Ui) {
        let Some(d) = self.selection.single().and_then(|id| self.get(id)) else {
            ui.weak(if self.selection.is_empty() {
                "Select a download to see its details."
            } else {
                "Several downloads selected."
            });
            return;
        };
        egui::ScrollArea::vertical()
            .id_salt("details")
            .show(ui, |ui| {
                egui::Grid::new("details_grid")
                    .num_columns(2)
                    .spacing([14.0, 4.0])
                    .striped(false)
                    .show(ui, |ui| {
                        let row = |ui: &mut Ui, k: &str, v: String| {
                            ui.label(RichText::new(k).weak());
                            ui.add(egui::Label::new(v).selectable(true).wrap());
                            ui.end_row();
                        };
                        row(ui, "Name", d.display_name());
                        row(ui, "URL", d.url.clone());
                        row(ui, "Folder", d.dir.display().to_string());
                        let size = match d.total {
                            Some(t) => {
                                format!("{} of {} ({} bytes)", human(d.downloaded), human(t), t)
                            }
                            None => format!("{} (size unknown)", human(d.downloaded)),
                        };
                        row(ui, "Size", size);
                        let mut status = state_text(d);
                        if let Some(n) = &d.note {
                            status = format!("{status} — {n}");
                        }
                        if d.state == State::Running {
                            status = format!(
                                "{status}, {} connection(s), {}/s",
                                d.connections,
                                human(d.speed)
                            );
                        }
                        if d.retries > 0 {
                            status = format!("{status}, {} retries", d.retries);
                        }
                        row(ui, "Status", status);
                        if let Some(e) = &d.error {
                            ui.label(RichText::new("Error").weak());
                            ui.add(
                                egui::Label::new(
                                    RichText::new(e).color(ui.visuals().error_fg_color),
                                )
                                .selectable(true)
                                .wrap(),
                            );
                            ui.end_row();
                        }
                        row(ui, "Added", ago(d.added_at));
                        if let Some(f) = d.finished_at {
                            row(ui, "Finished", ago(f));
                        }
                        if let Some(s) = d.average_speed() {
                            row(ui, "Average speed", format!("{}/s", human(s)));
                        }
                        if let Some(c) = &d.options.checksum {
                            let verified = if d.state == State::Done {
                                format!("  {} verified", icon::CHECK)
                            } else {
                                String::new()
                            };
                            row(ui, "Checksum", format!("{c}{verified}"));
                        }
                        if let Some(h) = &d.sha256 {
                            row(ui, "SHA-256", h.clone());
                        }
                    });
            });
    }

    // ------------------------------------------------------------ input and actions

    fn shortcuts(&mut self, ctx: &egui::Context, acts: &mut Vec<Action>) {
        if self.dialog.is_some() {
            return;
        }
        // Don't steal keys from text fields.
        if ctx.egui_wants_keyboard_input() {
            return;
        }
        let visible: Vec<Id> = self.visible().iter().map(|d| d.id).collect();
        ctx.input_mut(|i| {
            if i.consume_shortcut(&NEW) {
                acts.push(Action::Open(Dialog::Add(AddDialog::new(
                    String::new(),
                    self.snap.settings.as_ref(),
                ))));
            }
            if i.consume_shortcut(&BATCH) {
                acts.push(Action::Open(Dialog::Batch(BatchDialog::new(
                    String::new(),
                    self.snap.settings.as_ref(),
                ))));
            }
            if i.consume_shortcut(&SETTINGS)
                && let Some(s) = &self.snap.settings
            {
                acts.push(Action::Open(Dialog::Settings(SettingsDialog::new(
                    s,
                    self.minimize_to_tray,
                    self.theme,
                ))));
            }
            if i.consume_shortcut(&QUIT) {
                acts.push(Action::Quit);
            }
            if i.consume_shortcut(&SELECT_ALL) {
                self.selection.select_all(&visible);
            }
            // Shift first: a key without modifiers also matches when Shift is held.
            if !self.menu_open {
                for (modifiers, shift) in [(Modifiers::SHIFT, true), (Modifiers::NONE, false)] {
                    for (key, down) in [(Key::ArrowUp, false), (Key::ArrowDown, true)] {
                        for _ in 0..i.count_and_consume_key(modifiers, key) {
                            self.scroll_to = self.selection.step(down, shift, &visible);
                        }
                    }
                }
            }
            for (modifiers, delete_files) in [(Modifiers::SHIFT, true), (Modifiers::NONE, false)] {
                if i.consume_key(modifiers, Key::Delete) && !self.selection.is_empty() {
                    let sel = self.selected();
                    // Nothing is lost when finished ones leave the list, so don't ask.
                    if !delete_files
                        && !sel.is_empty()
                        && sel.iter().all(|d| d.state == State::Done)
                    {
                        let ids = Ids::Ids(sel.iter().map(|d| d.id).collect());
                        self.selection.clear();
                        acts.push(Action::Send(Request::Remove { ids, delete_files }));
                    } else {
                        acts.push(Action::Remove { delete_files });
                    }
                }
            }
            if !self.menu_open && i.consume_key(Modifiers::NONE, Key::Escape) {
                acts.push(Action::Hide);
            }
            // Ctrl+V anywhere outside a text field: add the links in the clipboard.
            for e in &i.events {
                if let egui::Event::Paste(text) = e {
                    acts.push(Action::Paste(text.clone()));
                }
            }
            // Text files dropped on the window: add the links in them.
            for f in &i.raw.dropped_files {
                match read_dropped(f.path()) {
                    Ok(text) => acts.push(Action::Paste(text)),
                    Err(e) => self.message = Some((e, Instant::now())),
                }
            }
        });
    }

    fn apply(&mut self, ctx: &egui::Context, act: Action) {
        match act {
            Action::Send(req) => self.backend.send(req),
            Action::Open(d) => self.dialog = Some(d),
            Action::Remove { delete_files } => {
                let sel = self.selected();
                if !sel.is_empty() {
                    let names = sel.iter().map(|d| d.display_name()).collect();
                    self.dialog = Some(Dialog::Remove(RemoveDialog::new(
                        self.selection.ids(),
                        names,
                        delete_files,
                    )));
                }
            }
            Action::OpenFile(id) => {
                if let Some(path) = self.get(id).and_then(Download::path) {
                    self.open(&path);
                }
            }
            Action::OpenFolder(id) => {
                if let Some(dir) = self.get(id).map(|d| d.dir.clone()) {
                    self.open(&dir);
                }
            }
            Action::CopyUrl(id) => {
                if let Some(url) = self.get(id).map(|d| d.url.clone()) {
                    ctx.copy_text(url);
                    self.say("URL copied");
                }
            }
            Action::Paste(text) => {
                let found = urls::extract(&text);
                let settings = self.snap.settings.as_ref();
                match found.len() {
                    0 => self.say("No links found in the pasted text"),
                    1 => {
                        self.dialog = Some(Dialog::Add(AddDialog::new(found[0].clone(), settings)))
                    }
                    _ => self.dialog = Some(Dialog::Batch(BatchDialog::new(text, settings))),
                }
            }
            Action::Quit => ctx.send_viewport_cmd(egui::ViewportCommand::Close),
            Action::Hide => {
                // logic() would turn a minimise into a close anyway; closing at once avoids
                // depending on the window manager reporting the minimised state.
                let cmd = if self.minimize_to_tray && crate::instance::tray_available() {
                    egui::ViewportCommand::Close
                } else {
                    egui::ViewportCommand::Minimized(true)
                };
                ctx.send_viewport_cmd(cmd);
            }
            Action::StopService => {
                self.backend.quit();
                ctx.send_viewport_cmd(egui::ViewportCommand::Close);
            }
        }
    }

    fn open(&mut self, path: &Path) {
        if !path.exists() {
            self.say(format!("{} does not exist", path.display()));
            return;
        }
        match std::process::Command::new("xdg-open").arg(path).spawn() {
            Ok(mut child) => drop(std::thread::spawn(move || child.wait())),
            Err(e) => self.say(format!("Could not open {}: {e}", path.display())),
        }
    }

    fn dialog(&mut self, ctx: &egui::Context) {
        let Some(dialog) = &mut self.dialog else {
            return;
        };
        // Each kind has its own id, so a small dialog doesn't keep the size of a big one.
        let kind = match dialog {
            Dialog::Add(_) => "add",
            Dialog::Batch(_) => "batch",
            Dialog::Settings(_) => "settings",
            Dialog::Remove(_) => "remove",
            Dialog::About => "about",
        };
        let modal = egui::Modal::new(egui::Id::unique(("rget-dialog", kind))).show(ctx, |ui| {
            ui.set_max_width(560.0);
            match dialog {
                Dialog::Add(d) => d.ui(ui),
                Dialog::Batch(d) => d.ui(ui),
                Dialog::Remove(d) => d.ui(ui),
                Dialog::Settings(d) => match d.ui(ui) {
                    Err(()) => Outcome::Close,
                    Ok(None) => Outcome::Open,
                    Ok(Some(saved)) => {
                        // Several settings may change; send them in order, then close.
                        for r in saved.requests {
                            self.backend.send(r);
                        }
                        self.minimize_to_tray = saved.minimize_to_tray;
                        self.theme = saved.theme;
                        if let Some(on) = saved.autostart
                            && let Err(e) = crate::autostart::set(on)
                        {
                            self.message = Some((format!("Start at login: {e:#}"), Instant::now()));
                        }
                        Outcome::Close
                    }
                },
                Dialog::About => {
                    ui.vertical_centered(|ui| {
                        ui.label(RichText::new(icon::DOWNLOAD_SIMPLE).size(48.0));
                        ui.heading(format!("rget {}", env!("CARGO_PKG_VERSION")));
                        ui.label("A simple, reliable download manager.");
                        ui.hyperlink_to("Licence: MIT", "https://opensource.org/license/mit");
                        ui.add_space(8.0);
                        if ui.button("Close").clicked()
                            || ui.input(|i| i.key_pressed(Key::Escape) || i.key_pressed(Key::Enter))
                        {
                            return Outcome::Close;
                        }
                        Outcome::Open
                    })
                    .inner
                }
            }
        });
        let outcome = if modal.should_close() {
            Outcome::Close
        } else {
            modal.inner
        };
        match outcome {
            Outcome::Open => {}
            Outcome::Close => self.dialog = None,
            Outcome::Send(req) => {
                if matches!(req, Request::Remove { .. }) {
                    self.selection.clear();
                }
                self.backend.send(req);
                self.dialog = None;
            }
        }
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        // Minimised with a tray icon to come back from: close instead, freeing the window's
        // memory. The tray (or running rget again) opens it as it was.
        let minimized = ctx.input(|i| i.viewport().minimized).unwrap_or(false);
        if minimized && self.minimize_to_tray && crate::instance::tray_available() {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.apply_theme(&ctx);
        self.snap = self.backend.snapshot();
        let messages = self.backend.take_messages();
        if !messages.is_empty() {
            self.say(messages.join(" · "));
        }
        if let Some((_, at)) = &self.message {
            match MESSAGE_TIME.checked_sub(at.elapsed()) {
                Some(left) => ctx.request_repaint_after(left),
                None => self.message = None,
            }
        }
        let t = title(&self.snap.downloads);
        if t != self.title {
            ctx.send_viewport_cmd(egui::ViewportCommand::Title(t.clone()));
            self.title = t;
        }

        let mut acts = Vec::new();
        self.shortcuts(&ctx, &mut acts);

        let mut details = self.details;
        egui::Panel::top("menu").show(ui, |ui| self.menu_bar(ui, &mut acts, &mut details));
        self.details = details;
        egui::Panel::top("toolbar")
            .frame(
                egui::Frame::side_top_panel(ui.style()).inner_margin(egui::Margin::symmetric(8, 6)),
            )
            .show(ui, |ui| self.toolbar(ui, &mut acts));
        egui::Panel::bottom("status").show(ui, |ui| self.status_bar(ui));
        egui::Panel::left("filters")
            .resizable(false)
            .exact_size(150.0)
            .show(ui, |ui| self.sidebar(ui));
        if self.details {
            egui::Panel::bottom("details")
                .resizable(true)
                .default_size(170.0)
                .min_size(110.0)
                .show(ui, |ui| {
                    ui.add_space(4.0);
                    self.details_panel(ui);
                });
        }
        egui::CentralPanel::default().show(ui, |ui| self.table(ui, &mut acts));

        self.dialog(&ctx);
        self.menu_open = ctx.any_popup_open();
        for a in acts {
            self.apply(&ctx, a);
        }
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(
            storage,
            "rget",
            &Saved {
                filter: self.filter,
                details: self.details,
                minimize_to_tray: self.minimize_to_tray,
                theme: self.theme,
            },
        );
    }
}

/// Finds characters that our fonts lack, such as Chinese, in the fonts of the system. Listing
/// those is slow and rarely needed, so it starts with the first such character.
fn system_fonts() -> Arc<dyn FontProvider> {
    let fonts = OnceLock::new();
    Arc::new(move |request: &FallbackRequest<'_>| {
        fonts
            .get_or_init(egui_system_font_provider::SystemFontProvider::new)
            .font_for(request)
    })
}

fn state_icon(d: &Download, ui: &Ui) -> (&'static str, Color32) {
    let v = ui.visuals();
    match d.state {
        State::Running if d.note.as_deref().is_some_and(|n| n.starts_with("retrying")) => {
            (icon::ARROW_CLOCKWISE, v.warn_fg_color)
        }
        State::Running => (icon::ARROW_CIRCLE_DOWN, RUNNING_BLUE),
        State::Queued => (icon::CLOCK, v.weak_text_color()),
        State::Paused => (icon::PAUSE_CIRCLE, v.weak_text_color()),
        State::Done => (icon::CHECK_CIRCLE, DONE_GREEN),
        State::Failed => (icon::WARNING_CIRCLE, v.error_fg_color),
    }
}

fn state_text(d: &Download) -> String {
    match d.state {
        State::Queued => "Queued",
        State::Running => "Downloading",
        State::Paused => "Paused",
        State::Done => "Finished",
        State::Failed => "Failed",
    }
    .into()
}

fn ago(t: i64) -> String {
    let s = (now_unix() - t).max(0) as u64;
    match s {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", s / 60),
        3600..86400 => format!("{} h ago", s / 3600),
        _ => format!("{} days ago", s / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_app() -> App {
        App {
            backend: Backend::idle(),
            snap: Snapshot::default(),
            filter: Filter::All,
            details: true,
            selection: Selection::default(),
            scroll_to: None,
            dialog: None,
            menu_open: false,
            message: None,
            title: String::new(),
            minimize_to_tray: true,
            theme: ThemePreference::Light,
            system: None,
        }
    }

    #[test]
    fn shift_del_also_deletes_the_files() {
        let mut app = test_app();
        app.selection.select_all(&[1]);
        for (modifiers, expected) in [(Modifiers::NONE, false), (Modifiers::SHIFT, true)] {
            let input = egui::RawInput {
                events: vec![
                    egui::Event::ModifiersChanged(modifiers),
                    egui::Event::Key {
                        key: Key::Delete,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers,
                    },
                ],
                ..Default::default()
            };
            let mut acts = Vec::new();
            egui::Context::default()
                .run_ui(input, |ui| app.shortcuts(ui.ctx(), &mut acts))
                .drop_without_applying_deltas();
            assert!(
                matches!(acts[..], [Action::Remove { delete_files }] if delete_files == expected)
            );
        }
    }

    #[test]
    fn rows_are_selected_with_mouse_and_keys() {
        let mut app = test_app();
        app.snap.downloads = (1..=50)
            .map(|id| Download {
                id,
                url: format!("http://x/{id}"),
                dir: "/dl".into(),
                file_name: None,
                options: Default::default(),
                state: State::Done,
                downloaded: 1,
                total: Some(1),
                error: None,
                sha256: None,
                added_at: 0,
                finished_at: None,
                received: 0,
                active_ms: 0,
                speed: 0,
                connections: 0,
                retries: 0,
                note: None,
            })
            .collect();
        let ctx = egui::Context::default();
        let mut frame = |modifiers, event: Option<egui::Event>| {
            let mut events = vec![egui::Event::ModifiersChanged(modifiers)];
            events.extend(event);
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(900.0, 300.0),
                )),
                events,
                ..Default::default()
            };
            let mut acts = Vec::new();
            ctx.run_ui(input, |ui| {
                app.shortcuts(ui.ctx(), &mut acts);
                app.table(ui, &mut acts);
            })
            .drop_without_applying_deltas();
            (app.selection.ids(), acts)
        };
        let key = |key, modifiers| {
            Some(egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            })
        };
        let (none, shift, ctrl) = (
            Modifiers::NONE,
            Modifiers::SHIFT,
            Modifiers::CTRL | Modifiers::COMMAND,
        );
        frame(none, None);
        frame(none, None);
        let mut click = |y, modifiers| {
            let pos = egui::pos2(200.0, y);
            frame(modifiers, Some(egui::Event::PointerMoved(pos)));
            for pressed in [true, false] {
                let event = egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed,
                    modifiers,
                };
                frame(modifiers, Some(event));
            }
            frame(modifiers, None).0
        };
        let first = click(60.0, none);
        assert_eq!(first.len(), 1);
        let two = click(150.0, ctrl);
        assert!(two.len() == 2 && two[0] == first[0], "{two:?}");
        assert_eq!(click(150.0, ctrl), first, "Ctrl+click again takes it out");
        assert_eq!(click(60.0, none), first);

        frame(shift, key(Key::ArrowDown, shift));
        let (ids, _) = frame(shift, key(Key::ArrowDown, shift));
        assert_eq!(ids, [first[0], first[0] + 1, first[0] + 2]);

        let (ids, _) = frame(ctrl, key(Key::A, ctrl));
        assert_eq!(ids.len(), 50);
        let (ids, acts) = frame(none, key(Key::Delete, none));
        assert!(ids.is_empty());
        assert!(
            matches!(
                &acts[..],
                [Action::Send(Request::Remove { ids: Ids::Ids(ids), delete_files: false })]
                    if ids.len() == 50
            ),
            "finished: removed without asking, files kept"
        );

        frame(ctrl, key(Key::A, ctrl));
        let (_, acts) = frame(shift, key(Key::Delete, shift));
        assert!(
            matches!(acts[..], [Action::Remove { delete_files: true }]),
            "deleting files always asks"
        );

        app.snap.downloads[7].state = State::Paused;
        app.selection.select_all(&[7, 8]);
        let input = egui::RawInput {
            events: key(Key::Delete, none).into_iter().collect(),
            ..Default::default()
        };
        let mut acts = Vec::new();
        egui::Context::default()
            .run_ui(input, |ui| app.shortcuts(ui.ctx(), &mut acts))
            .drop_without_applying_deltas();
        assert!(
            matches!(
                acts[..],
                [Action::Remove {
                    delete_files: false
                }]
            ),
            "one is not finished: ask"
        );
    }

    #[test]
    fn the_theme_is_remembered() {
        // Saved by a version without themes.
        let old: Saved = serde_json::from_str(r#"{"details":false}"#).unwrap();
        assert!(!old.details && old.theme == ThemePreference::System);
        let saved = Saved {
            theme: ThemePreference::Light,
            ..old
        };
        let text = serde_json::to_string(&saved).unwrap();
        let again: Saved = serde_json::from_str(&text).unwrap();
        assert_eq!(again.theme, ThemePreference::Light);
    }

    #[test]
    fn the_theme_setting_is_applied() {
        let mut app = test_app();
        let ctx = egui::Context::default();
        for theme in [ThemePreference::Light, ThemePreference::Dark] {
            app.theme = theme;
            app.apply_theme(&ctx);
            assert_eq!(ctx.options(|o| o.theme_preference), theme);
        }
        assert!(app.system.is_none(), "the desktop is only asked for Auto");
    }
}
