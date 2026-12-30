use crate::audio::{AudioEngine, QueueItem};
use crate::config::{
    default_right_panel_width, hex_to_rgb, rgb_to_hex, AppSettings, AppState, Folder, RoutingMode,
    SoundEntry, RIGHT_PANEL_WIDTH_RANGE,
};
use crate::pulse_devices::{self, AudioDevice, DeviceKind};
use egui::{epaint::Shadow, Color32, Context, Stroke, Ui, Visuals};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use uuid::Uuid;

const SUPPORTED_EXTENSIONS: &[&str] = &[
    "mp3", "wav", "ogg", "oga", "flac", "m4a", "m4b", "aac", "opus", "mp4", "webm", "mkv", "aiff", "aif",
];

fn playback_time_label(position: f64, duration: Option<f64>) -> String {
    let format_time = |seconds: f64| {
        if duration.is_some_and(|total| total < 1.0) {
            format!("{seconds:.2}s")
        } else {
            let seconds = seconds as u64;
            format!("{:02}:{:02}", seconds / 60, seconds % 60)
        }
    };
    let current = format_time(position);
    match duration {
        Some(total) => format!("{current} / {}", format_time(total)),
        None => current,
    }
}

#[derive(Clone, Copy)]
struct PlaybackSeekPreview {
    play_id: Uuid,
    position: f64,
    origin: f64,
}

fn playback_timeline(
    ui: &mut Ui,
    play_id: Uuid,
    progress: f64,
    duration: Option<f64>,
    can_seek: bool,
) -> Option<f64> {
    ui.horizontal(|ui| {
        let Some(duration) = duration else {
            ui.add(egui::Label::new(playback_time_label(progress, None)).wrap(false));
            ui.add(egui::ProgressBar::new(0.0));
            return None;
        };

        let full_time = playback_time_label(duration, Some(duration));
        let font = egui::TextStyle::Body.resolve(ui.style());
        let color = ui.visuals().text_color();
        let label_width = ui.fonts(|fonts| {
            fonts.layout_no_wrap(full_time, font, color).size().x
        });
        let width = (ui.available_width() - label_width - ui.spacing().item_spacing.x).max(24.0);
        let current = progress.clamp(0.0, duration);

        let preview_id = egui::Id::new("playback_seek_preview");
        let preview = ui.data(|data| data.get_temp::<PlaybackSeekPreview>(preview_id))
            .filter(|preview| preview.play_id == play_id);
        if !can_seek {
            if preview.is_some() {
                ui.data_mut(|data| data.remove::<PlaybackSeekPreview>(preview_id));
            }
            ui.add(egui::ProgressBar::new((current / duration) as f32).desired_width(width));
            ui.add(egui::Label::new(playback_time_label(current, Some(duration))).wrap(false));
            return None;
        }

        let mut position = preview.map_or(current, |preview| preview.position);
        let (response, changed) = ui.push_id(play_id, |ui| {
            ui.spacing_mut().slider_width = width;
            let slider = ui.add(egui::Slider::new(&mut position, 0.0..=duration)
                .handle_shape(egui::style::HandleShape::Circle)
                .show_value(false)
                .trailing_fill(true)
                .smart_aim(false));
            // egui's slider senses drags only, so also register clicks between frames.
            let response = ui.interact(slider.rect, slider.id, egui::Sense::click_and_drag());
            (response, slider.changed())
        }).inner;
        ui.add(egui::Label::new(playback_time_label(position, Some(duration))).wrap(false));

        let primary = egui::PointerButton::Primary;
        if response.is_pointer_button_down_on() && ui.input(|input| input.pointer.button_down(primary)) {
            let origin = preview.map_or(current, |preview| preview.origin);
            let rect = response.rect;
            // Match the circular handle's travel range in egui 0.27.
            let handle_radius = rect.height() / 2.5;
            let x = egui::lerp(rect.x_range().shrink(handle_radius), (origin / duration) as f32);
            ui.painter().circle_filled(
                egui::pos2(x, rect.center().y),
                handle_radius * 0.55,
                ui.visuals().text_color(),
            );
            ui.data_mut(|data| data.insert_temp(preview_id, PlaybackSeekPreview { play_id, position, origin }));
            return None;
        }
        if preview.is_some() {
            ui.data_mut(|data| data.remove::<PlaybackSeekPreview>(preview_id));
        }
        (response.drag_stopped_by(primary)
            || response.clicked_by(primary)
            || (changed && response.interact_pointer_pos().is_none()))
            .then_some(position)
    }).inner
}

#[cfg(test)]
mod playback_timeline_tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn time_and_progress_bar_stay_on_the_same_row_on_a_narrow_panel() {
        for can_seek in [false, true] {
            let ctx = Context::default();
            let mut visuals = Visuals::dark();
            let bar_color = Color32::from_rgb(234, 165, 43);
            visuals.selection.bg_fill = bar_color;
            ctx.set_visuals(visuals);
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(116.0, 100.0))),
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        playback_timeline(ui, Uuid::nil(), 12.0, Some(75.0), can_seek);
                    });
                },
            );
            let time = output.shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Text(text) if text.galley.job.text == "00:12 / 01:15" => Some(text),
                _ => None,
            }).expect("playback time should be visible");
            assert_eq!(time.galley.rows.len(), 1);
            let bar = output.shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Rect(rect) if rect.fill == bar_color => Some(rect),
                _ => None,
            }).expect("playback bar should be visible");
            assert!(bar.rect.right() <= time.pos.x);
            assert!((bar.rect.center().y - (time.pos.y + time.galley.size().y / 2.0)).abs() < 2.0);
        }
    }

    #[test]
    fn click_and_drag_each_commit_one_seek_on_release() {
        let ctx = Context::default();
        let play_id = Uuid::new_v4();
        let progress = Cell::new(1.0);
        let marker = Cell::new(None);
        let marker_color = Color32::from_rgb(234, 165, 43);
        let mut visuals = Visuals::dark();
        visuals.override_text_color = Some(marker_color);
        ctx.set_visuals(visuals);
        let frame = |events| {
            let mut seek = None;
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(400.0, 160.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        seek = playback_timeline(ui, play_id, progress.get(), Some(10.0), true);
                    });
                },
            );
            marker.set(output.shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Circle(circle) if circle.fill == marker_color => Some(circle.center),
                _ => None,
            }));
            seek
        };
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };

        let middle = egui::pos2(160.0, 16.0);
        assert_eq!(frame(vec![egui::Event::PointerMoved(middle)]), None);
        assert_eq!(marker.get(), None);
        assert_eq!(frame(vec![button(middle, true)]), None);
        assert!(marker.get().is_some(), "the marker appears in the press frame");
        let clicked = frame(vec![button(middle, false)]).unwrap();
        assert!((3.0..7.0).contains(&clicked));
        assert_eq!(marker.get(), None);
        assert_eq!(frame(vec![]), None);

        let later = egui::pos2(270.0, 16.0);
        let quick_click = frame(vec![
            egui::Event::PointerMoved(later),
            button(later, true),
            button(later, false),
        ]).unwrap();
        assert!(quick_click > clicked + 2.0);
        assert_eq!(frame(vec![]), None);

        assert_eq!(frame(vec![egui::Event::PointerMoved(middle)]), None);
        assert_eq!(frame(vec![button(middle, true)]), None);
        let origin = marker.get().unwrap();
        progress.set(2.0);
        assert_eq!(frame(vec![]), None);
        assert_eq!(marker.get(), Some(origin));
        assert_eq!(frame(vec![egui::Event::PointerMoved(later)]), None);
        assert_eq!(marker.get(), Some(origin));
        let dragged = frame(vec![button(later, false)]).unwrap();
        assert!(dragged > clicked + 2.0);
        assert_eq!(marker.get(), None);
        assert_eq!(frame(vec![]), None);
    }
}

#[derive(Clone, Copy, PartialEq)]
enum SortOrder {
    TimeAsc,
    TimeDesc,
    AlphaAsc,
    AlphaDesc,
}

struct CardColors {
    bg: Color32,
    selected: Color32,
    missing: Color32,
    missing_selected: Color32,
    btn_normal: Color32,
}

#[derive(Clone)]
struct ImportRequest {
    source_label: String,
    source_path: Option<PathBuf>,
    audio_paths: Vec<PathBuf>,
    format_selection: BTreeMap<String, bool>,
}

#[allow(dead_code)]
enum PendingAction {
    DeleteSound(Vec<Uuid>),
    DeleteFolder(Uuid),
    ClearAllSounds,
}

#[derive(Clone, Debug, PartialEq)]
enum KeybindTarget {
    Sound(Uuid),
    Program(ProgramHotkey),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProgramHotkey {
    StopAll,
    ClearQueue,
    StopPlaying,
    Overlap,
}

impl ProgramHotkey {
    const ALL: [Self; 4] = [Self::StopAll, Self::ClearQueue, Self::StopPlaying, Self::Overlap];

    fn label(self) -> &'static str {
        match self {
            Self::StopAll => "Stop all",
            Self::ClearQueue => "Clear queue",
            Self::StopPlaying => "Stop playing",
            Self::Overlap => "Toggle overlap",
        }
    }

    fn binding(self, settings: &AppSettings) -> &Option<String> {
        match self {
            Self::StopAll => &settings.stop_all_hotkey,
            Self::ClearQueue => &settings.clear_queue_hotkey,
            Self::StopPlaying => &settings.stop_playing_hotkey,
            Self::Overlap => &settings.overlap_hotkey,
        }
    }

    fn set_binding(self, settings: &mut AppSettings, binding: Option<String>) {
        match self {
            Self::StopAll => settings.stop_all_hotkey = binding,
            Self::ClearQueue => settings.clear_queue_hotkey = binding,
            Self::StopPlaying => settings.stop_playing_hotkey = binding,
            Self::Overlap => settings.overlap_hotkey = binding,
        }
    }
}

struct FolderDrag(Uuid);

fn folder_label(ui: &mut Ui, id: Uuid, name: &str, selected: bool) -> egui::Response {
    let response = ui.push_id(id, |ui| {
        ui.selectable_label(selected, format!("📁 {name}"))
            .interact(egui::Sense::drag())
    }).inner;
    if response.drag_started_by(egui::PointerButton::Primary) {
        response.dnd_set_drag_payload(FolderDrag(id));
    }
    response
}

fn folder_drop(ui: &Ui, rows: &[egui::Rect]) -> Option<(Uuid, usize)> {
    let ctx = ui.ctx();
    let folder = egui::DragAndDrop::payload::<FolderDrag>(ctx)?;
    if ui.input(|input| input.pointer.primary_down()) {
        ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
    }
    let gap = ui.spacing().item_spacing.y * 0.5;
    let bounds = egui::Rect::from_min_max(
        egui::pos2(ui.max_rect().left(), rows.first()?.top() - gap),
        egui::pos2(ui.max_rect().right(), rows.last()?.bottom() + gap),
    );
    if !ui.rect_contains_pointer(bounds) {
        return None;
    }
    let pointer = ui.input(|input| input.pointer.interact_pos())?;
    let insertion = rows.partition_point(|row| row.center().y < pointer.y);
    let y = rows.get(insertion).map_or(bounds.bottom(), |row| row.top() - gap);
    ui.painter().hline(bounds.x_range(), y, Stroke::new(2.0, ui.visuals().text_color()));
    if !ui.input(|input| input.pointer.button_released(egui::PointerButton::Primary)) {
        return None;
    }

    egui::DragAndDrop::clear_payload(ctx);
    Some((folder.0, insertion))
}

#[cfg(test)]
mod folder_drag_tests {
    use super::*;

    #[test]
    fn moving_a_folder_preserves_the_active_folder_and_membership() {
        let ctx = Context::default();
        let mut state = AppState::new_empty();
        let ids = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        let sound_id = Uuid::new_v4();
        state.folders = ids.into_iter().enumerate().map(|(index, id)| Folder {
            id,
            name: format!("Folder {}", index + 1),
            sound_ids: if index == 0 { vec![sound_id] } else { Vec::new() },
        }).collect();
        state.active_folder = Some(ids[1]);

        let frame = |state: &mut AppState, events| {
            let mut rows = Vec::new();
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO, egui::vec2(320.0, 220.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        egui::ScrollArea::vertical().show(ui, |ui| {
                            for folder in &state.folders {
                                let response = folder_label(ui, folder.id, &folder.name, state.active_folder == Some(folder.id));
                                rows.push(response.rect);
                                if response.clicked() {
                                    state.active_folder = Some(folder.id);
                                }
                            }
                            if let Some((id, insertion)) = folder_drop(ui, &rows) {
                                state.move_folder(id, insertion);
                            }
                        });
                    });
                },
            );
            (rows, output.platform_output.cursor_icon)
        };
        let drag = |state: &mut AppState, from, to| {
            let button = |pos, pressed| egui::Event::PointerButton {
                pos,
                pressed,
                button: egui::PointerButton::Primary,
                modifiers: egui::Modifiers::NONE,
            };
            let (_, hovered) = frame(state, vec![egui::Event::PointerMoved(from)]);
            assert_eq!(hovered, egui::CursorIcon::Default);
            frame(state, vec![button(from, true)]);
            let (_, dragged) = frame(state, vec![egui::Event::PointerMoved(to)]);
            assert_eq!(dragged, egui::CursorIcon::Grabbing);
            let (_, released) = frame(state, vec![button(to, false)]);
            assert_eq!(released, egui::CursorIcon::Default);
        };

        let (rows, _) = frame(&mut state, vec![]);
        drag(&mut state, rows[0].center(), rows[2].center_bottom() - egui::vec2(0.0, 2.0));
        assert_eq!(state.folders.iter().map(|folder| folder.id).collect::<Vec<_>>(), [ids[1], ids[2], ids[0]]);
        assert_eq!(state.folders[2].sound_ids, vec![sound_id]);
        assert_eq!(state.active_folder, Some(ids[1]));

        let (rows, _) = frame(&mut state, vec![]);
        drag(&mut state, rows[2].center(), rows[0].center_top() + egui::vec2(0.0, 2.0));
        assert_eq!(state.folders.iter().map(|folder| folder.id).collect::<Vec<_>>(), ids);
        assert_eq!(state.active_folder, Some(ids[1]));
    }
}

#[derive(Clone, Debug)]
struct KeybindCapture {
    target: KeybindTarget,
    in_settings: bool,
    ctrl: bool,
    shift: bool,
    alt: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub enum DownloadStatus {
    Queued,
    Downloading,
    Finished,
    Failed,
}

#[derive(Clone, Debug)]
pub struct DownloadTask {
    pub id: Uuid,
    pub url: String,
    pub command: String,
    pub status: DownloadStatus,
    pub log_output: String,
    pub auto_import: bool,
    pub target_folder: Option<Uuid>,
    pub download_dir: Option<PathBuf>,
}

pub enum DownloadMsg {
    LogLine(Uuid, String),
    Finished(Uuid, bool),
}

pub struct SoundboardApp {
    pub state: AppState,
    pub audio: AudioEngine,
    pub selected_sounds: HashSet<Uuid>,
    pub selected_queue_id: Option<Uuid>,
    pub show_settings: bool,
    pub active_settings_tab: usize,
    pub hotkey_rx: Option<std::sync::mpsc::Receiver<crate::GlobalEvent>>,
    pub search_query: String,
    
    pub show_download_window: bool,
    pub download_url: String,
    pub download_audio_only: bool,
    pub download_embed_thumb: bool,
    pub download_is_playlist: bool,
    pub download_custom_length: bool,
    pub download_time_from: String,
    pub download_time_to: String,
    pub download_use_default_path: bool,
    pub download_custom_path: Option<PathBuf>,
    pub download_custom_cmd: String,
    pub download_auto_import: bool,
    pub download_tasks: Vec<DownloadTask>,
    pub active_download_id: Option<Uuid>,
    pub selected_task_id: Option<Uuid>,
    active_pid: Arc<Mutex<Option<u32>>>,
    download_tx: Sender<DownloadMsg>,
    download_rx: Receiver<DownloadMsg>,

    sort_order: SortOrder,
    output_devices: Vec<AudioDevice>,
    input_devices: Vec<AudioDevice>,
    mic_source_exists: bool,
    mic_loopback_active: bool,
    pending_import: Option<ImportRequest>,
    active_sound_popup: Option<Uuid>,
    active_sound_popup_tab: usize,
    error_message: Option<String>,
    action_delete_sounds: Vec<Uuid>,
    action_remove_sounds_from_folder: Vec<Uuid>,
    show_new_folder_dialog: bool,
    new_folder_name: String,
    action_delete_folder: Option<Uuid>,
    show_clear_all_confirm: bool,
    last_selected_sound: Option<Uuid>,
    confirm_action: Option<PendingAction>,
    keybind_capture: Option<KeybindCapture>,
    dragged_queue_index: Option<usize>,
    metadata_tx: Sender<(Uuid, PathBuf)>,
    metadata_rx: Receiver<(Uuid, Option<u64>)>,
    hex_inputs: BTreeMap<String, String>,
}

impl SoundboardApp {
    pub fn new(state: AppState) -> Self {
        pulse_devices::ensure_mic_channel(state.settings.exposes_virtual_mic());

        let (output_devices, input_devices) = pulse_devices::list_devices();

        if state.settings.routing_mode == RoutingMode::VirtualMic && state.settings.mic_loopback_enabled {
            pulse_devices::set_mic_loopback(true, &state.settings.mic_loopback_source);
        }

        let (mic_source_exists, mut mic_loopback_active) = pulse_devices::mic_channel_status();
        if state.settings.routing_mode == RoutingMode::DirectTarget && mic_loopback_active
            && pulse_devices::set_mic_loopback(false, &state.settings.mic_loopback_source)
        {
            mic_loopback_active = false;
        }

        let audio = AudioEngine::init(
            state.settings.routing_mode.clone(),
            state.settings.direct_targets.clone(),
        );

        let (task_tx, task_rx) = channel::<(Uuid, PathBuf)>();
        let (res_tx, res_rx) = channel::<(Uuid, Option<u64>)>();

        std::thread::spawn(move || {
            while let Ok((id, path)) = task_rx.recv() {
                let duration = crate::config::compute_duration_fast(&path);
                let _ = res_tx.send((id, duration));
                std::thread::sleep(Duration::from_millis(5));
            }
        });

        for (id, sound) in &state.sounds {
            if sound.duration_secs.is_none() && sound.exists {
                let _ = task_tx.send((*id, sound.path.clone()));
            }
        }

        let (dl_tx, dl_rx) = channel::<DownloadMsg>();
        let default_audio = state.settings.download.audio_only;
        let default_thumb = state.settings.download.embed_thumbnail;

        let mut app = Self {
            state,
            audio,
            output_devices,
            input_devices,
            mic_source_exists,
            mic_loopback_active,
            hotkey_rx: None,
            search_query: String::new(),
            
            show_download_window: false,
            download_url: String::new(),
            download_audio_only: default_audio,
            download_embed_thumb: default_thumb,
            download_is_playlist: false,
            download_custom_length: false,
            download_time_from: String::new(),
            download_time_to: String::new(),
            download_use_default_path: true,
            download_custom_path: None,
            download_custom_cmd: String::new(),
            download_auto_import: true,
            download_tasks: Vec::new(),
            active_download_id: None,
            selected_task_id: None,
            active_pid: Arc::new(Mutex::new(None)),
            download_tx: dl_tx,
            download_rx: dl_rx,

            sort_order: SortOrder::TimeDesc,
            selected_sounds: HashSet::new(),
            selected_queue_id: None,
            show_settings: false,
            active_settings_tab: 0,
            pending_import: None,
            active_sound_popup: None,
            active_sound_popup_tab: 0,
            error_message: None,
            action_delete_sounds: Vec::new(),
            action_remove_sounds_from_folder: Vec::new(),
            show_new_folder_dialog: false,
            new_folder_name: String::new(),
            action_delete_folder: None,
            show_clear_all_confirm: false,
            last_selected_sound: None,
            confirm_action: None,
            keybind_capture: None,
            dragged_queue_index: None,
            metadata_tx: task_tx,
            metadata_rx: res_rx,
            hex_inputs: BTreeMap::new(),
        };

        app.rebuild_download_cmd();
        app
    }

    pub fn shutdown(&self) {
        self.kill_active_download();
        pulse_devices::remove_mic_channel();
    }

    fn kill_active_download(&self) {
        if let Ok(mut lock) = self.active_pid.lock() {
            if let Some(pid) = lock.take() {
                let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
            }
        }
    }

    fn rebuild_download_cmd(&mut self) {
        let folder = if self.download_use_default_path {
            self.state
                .settings
                .download
                .folder
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "FOLDER_NOT_SET".to_string())
        } else {
            self.download_custom_path
                .as_ref()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| "FOLDER_NOT_SET".to_string())
        };

        let url = if self.download_url.trim().is_empty() {
            "{url}"
        } else {
            self.download_url.trim()
        };

        let mut cmd = format!("yt-dlp \"{}\"", url);
        if self.download_audio_only {
            cmd.push_str(" -x");
        }
        if self.download_embed_thumb {
            cmd.push_str(" --embed-thumbnail");
        }
        if self.download_is_playlist {
            cmd.push_str(" --yes-playlist");
        } else {
            cmd.push_str(" --no-playlist");
        }
        if self.download_custom_length {
            let from = if self.download_time_from.trim().is_empty() {
                "0"
            } else {
                self.download_time_from.trim()
            };
            let to = if self.download_time_to.trim().is_empty() {
                "inf"
            } else {
                self.download_time_to.trim()
            };
            cmd.push_str(&format!(" --download-sections \"*{}-{}\"", from, to));
        }
        cmd.push_str(&format!(" -o \"{}/%(title)s.%(ext)s\"", folder));

        self.download_custom_cmd = cmd;
    }

    fn process_download_messages(&mut self) {
        while let Ok(msg) = self.download_rx.try_recv() {
            match msg {
                DownloadMsg::LogLine(id, line) => {
                    if let Some(task) = self.download_tasks.iter_mut().find(|t| t.id == id) {
                        task.log_output.push_str(&line);
                        task.log_output.push('\n');
                    }
                }
                DownloadMsg::Finished(id, success) => {
                    let mut auto_import_info = None;

                    if let Some(task) = self.download_tasks.iter_mut().find(|t| t.id == id) {
                        task.status = if success {
                            DownloadStatus::Finished
                        } else {
                            DownloadStatus::Failed
                        };
                        if success && task.auto_import {
                            auto_import_info = Some((task.target_folder, task.download_dir.clone()));
                        }
                    }

                    if let Some((target_folder, dl_dir_opt)) = auto_import_info {
                        if let Some(dl_dir) = dl_dir_opt {
                            let mut found_paths = Vec::new();
                            Self::collect_audio_files(&dl_dir, &mut found_paths);
                            let existing_paths: HashSet<_> = self.state.sounds.values().map(|s| s.path.clone()).collect();
                            let new_files: Vec<_> = found_paths.into_iter().filter(|p| !existing_paths.contains(p)).collect();
                            if !new_files.is_empty() {
                                self.import_sound_paths(new_files, target_folder);
                            }
                        }
                    }

                    if self.active_download_id == Some(id) {
                        self.active_download_id = None;
                    }
                    self.trigger_next_download();
                }
            }
        }
    }

    fn trigger_next_download(&mut self) {
        if self.active_download_id.is_some() {
            return;
        }

        let next_task = self
            .download_tasks
            .iter_mut()
            .find(|t| t.status == DownloadStatus::Queued);

        if let Some(task) = next_task {
            task.status = DownloadStatus::Downloading;
            let task_id = task.id;
            let cmd_str = task.command.clone();
            self.active_download_id = Some(task_id);

            let tx = self.download_tx.clone();
            let active_pid = self.active_pid.clone();

            std::thread::spawn(move || {
                let args = parse_cmd_string(&cmd_str);
                if args.is_empty() {
                    let _ = tx.send(DownloadMsg::LogLine(task_id, "Error: empty command".into()));
                    let _ = tx.send(DownloadMsg::Finished(task_id, false));
                    return;
                }

                let mut child = match Command::new(&args[0])
                    .args(&args[1..])
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                {
                    Ok(c) => c,
                    Err(e) => {
                        let _ = tx.send(DownloadMsg::LogLine(
                            task_id,
                            format!("Failed to execute command: {}", e),
                        ));
                        let _ = tx.send(DownloadMsg::Finished(task_id, false));
                        return;
                    }
                };

                let pid = child.id();
                if let Ok(mut lock) = active_pid.lock() {
                    *lock = Some(pid);
                }

                let stdout = child.stdout.take();
                let stderr = child.stderr.take();

                let tx_out = tx.clone();
                let handle_out = std::thread::spawn(move || {
                    if let Some(out) = stdout {
                        let reader = BufReader::new(out);
                        for line in reader.lines().flatten() {
                            let _ = tx_out.send(DownloadMsg::LogLine(task_id, line));
                        }
                    }
                });

                let tx_err = tx.clone();
                let handle_err = std::thread::spawn(move || {
                    if let Some(err) = stderr {
                        let reader = BufReader::new(err);
                        for line in reader.lines().flatten() {
                            let _ = tx_err.send(DownloadMsg::LogLine(task_id, line));
                        }
                    }
                });

                let _ = handle_out.join();
                let _ = handle_err.join();

                let status = child.wait();

                if let Ok(mut lock) = active_pid.lock() {
                    *lock = None;
                }

                let success = status.map(|s| s.success()).unwrap_or(false);
                let _ = tx.send(DownloadMsg::Finished(task_id, success));
            });
        }
    }

    fn refresh_devices(&mut self) {
        let (outputs, inputs) = pulse_devices::list_devices();
        self.output_devices = outputs;
        self.input_devices = inputs;
    }

    fn refresh_mic_channel_status(&mut self) {
        let (exists, loopback) = pulse_devices::mic_channel_status();
        self.mic_source_exists = exists;
        self.mic_loopback_active = loopback;
    }

    fn sync_mic_channel(&mut self) {
        pulse_devices::ensure_mic_channel(self.state.settings.exposes_virtual_mic());
        self.refresh_devices();
        self.refresh_mic_channel_status();
    }

    fn virtual_mic_output_setting(&mut self, ui: &mut Ui) {
        let mic_sink = &mut self.state.settings.mic_sink;
        let automatic = mic_sink.is_empty()
            || mic_sink == crate::audio::DEFAULT_DEVICE
            || mic_sink == pulse_devices::MIC_SINK_NAME;
        let current = if automatic {
            "Nisound (automatic)"
        } else {
            Self::device_label(&self.output_devices, mic_sink)
        }.to_owned();
        let mut changed = false;
        ui.horizontal(|ui| {
            ui.label("Soundboard output");
            egui::ComboBox::from_id_source("virtual_mic_output")
                .selected_text(current)
                .show_ui(ui, |ui| {
                    if ui.selectable_label(automatic, "Nisound (automatic)").clicked() && !automatic {
                        *mic_sink = crate::audio::DEFAULT_DEVICE.to_owned();
                        changed = true;
                    }
                    for device in &self.output_devices {
                        if device.name != pulse_devices::MIC_SINK_NAME {
                            changed |= ui.selectable_value(mic_sink, device.name.clone(), &device.description).changed();
                        }
                    }
                })
                .response
                .on_hover_text("For an external virtual sink, select its corresponding input in the receiving app.");
        });
        if changed {
            self.state.save();
        }
    }

    fn device_label<'a>(devices: &'a [AudioDevice], name: &'a str) -> &'a str {
        devices
            .iter()
            .find(|d| d.name == name)
            .map(|d| d.description.as_str())
            .unwrap_or(name)
    }

    fn color_from_key(&self, key: &str, fallback: [u8; 3]) -> Color32 {
        let rgb = self.state.settings.colors.get(key).copied().unwrap_or(fallback);
        Color32::from_rgb(rgb[0], rgb[1], rgb[2])
    }

    pub fn apply_custom_theme(&self, ctx: &Context) {
        let bg = self.color_from_key("Background", [24, 24, 32]);
        let panels = self.color_from_key("Panels", [30, 30, 42]);
        let btn_norm = self.color_from_key("Button Normal", [48, 52, 70]);
        let btn_hover = self.color_from_key("Button Hovered", [62, 68, 92]);
        let btn_act = self.color_from_key("Button Active", [78, 86, 116]);
        let text = self.color_from_key("Text", [230, 230, 240]);
        let accent = self.color_from_key("Accent / Selection", [137, 180, 250]);
        let border = self.color_from_key("Borders", [55, 58, 76]);
        let win_bg = self.color_from_key("Window Background", [32, 34, 46]);

        let mut visuals = Visuals::dark();
        visuals.panel_fill = panels;
        visuals.window_fill = win_bg;
        visuals.faint_bg_color = bg;
        visuals.extreme_bg_color = bg;

        visuals.widgets.noninteractive.bg_fill = panels;
        visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, text);
        visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, border);

        visuals.widgets.inactive.bg_fill = btn_norm;
        visuals.widgets.inactive.weak_bg_fill = btn_norm;
        visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, text);
        visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, border);

        visuals.widgets.hovered.bg_fill = btn_hover;
        visuals.widgets.hovered.weak_bg_fill = btn_hover;
        visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, text);
        visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, accent);

        visuals.widgets.active.bg_fill = btn_act;
        visuals.widgets.active.weak_bg_fill = btn_act;
        visuals.widgets.active.fg_stroke = Stroke::new(1.0, text);
        visuals.widgets.active.bg_stroke = Stroke::new(1.0, accent);

        visuals.widgets.open.bg_fill = btn_hover;
        visuals.widgets.open.weak_bg_fill = btn_hover;
        visuals.widgets.open.fg_stroke = Stroke::new(1.0, text);

        visuals.selection.bg_fill = accent;
        visuals.selection.stroke = Stroke::new(1.0, text);

        visuals.window_stroke = Stroke::new(1.0, border);
        visuals.window_shadow = Shadow::NONE;

        ctx.set_visuals(visuals);
    }

    fn execute_action(&mut self, action: PendingAction) {
        match action {
            PendingAction::DeleteSound(ids) => {
                for id in ids {
                    self.state.sounds.remove(&id);
                    for f in &mut self.state.folders {
                        f.sound_ids.retain(|s| s != &id);
                    }
                    self.selected_sounds.remove(&id);
                }
            }
            PendingAction::DeleteFolder(id) => {
                self.state.folders.retain(|f| f.id != id);
                if self.state.active_folder == Some(id) {
                    self.state.active_folder = None;
                }
            }
            PendingAction::ClearAllSounds => {
                self.state.sounds.clear();
                for f in &mut self.state.folders {
                    f.sound_ids.clear();
                }
                self.selected_sounds.clear();
            }
        }
        self.state.save();
    }

    fn clear_missing_sounds_in_scope(&mut self, folder_id: Option<Uuid>) {
        self.refresh_file_statuses(folder_id);
        let missing_ids: Vec<Uuid> = match folder_id {
            None => self
                .state
                .sounds
                .iter()
                .filter(|(_, s)| !s.exists)
                .map(|(id, _)| *id)
                .collect(),
            Some(f_id) => {
                if let Some(folder) = self.state.folders.iter().find(|f| f.id == f_id) {
                    folder
                        .sound_ids
                        .iter()
                        .filter_map(|id| self.state.sounds.get(id))
                        .filter(|s| !s.exists)
                        .map(|s| s.id)
                        .collect()
                } else {
                    Vec::new()
                }
            }
        };

        if !missing_ids.is_empty() {
            for id in missing_ids {
                self.state.sounds.remove(&id);
                for f in &mut self.state.folders {
                    f.sound_ids.retain(|s| s != &id);
                }
                self.selected_sounds.remove(&id);
            }
            self.state.save();
        }
    }

    fn refresh_file_statuses(&mut self, folder_id: Option<Uuid>) {
        match folder_id {
            None => self.state.validate_and_index(),
            Some(id) => {
                if let Some(folder) = self.state.folders.iter().find(|folder| folder.id == id) {
                    for sound_id in &folder.sound_ids {
                        if let Some(sound) = self.state.sounds.get_mut(sound_id) {
                            sound.exists = sound.path.exists();
                        }
                    }
                }
            }
        }
    }

    fn get_missing_sounds_count(&self, folder_id: Option<Uuid>) -> usize {
        match folder_id {
            None => self.state.sounds.values().filter(|s| !s.exists).count(),
            Some(f_id) => {
                if let Some(folder) = self.state.folders.iter().find(|f| f.id == f_id) {
                    folder
                        .sound_ids
                        .iter()
                        .filter_map(|id| self.state.sounds.get(id))
                        .filter(|s| !s.exists)
                        .count()
                } else {
                    0
                }
            }
        }
    }

    fn get_effective_volume(&self, sound: &SoundEntry) -> (f32, f32) {
        if sound.use_global_volume {
            (self.state.settings.global_volume_playback, self.state.settings.global_volume_out)
        } else {
            (sound.volume_playback, sound.volume_out)
        }
    }

    fn clear_queue(&mut self) {
        self.audio.clear_queue();
        self.selected_queue_id = None;
        self.dragged_queue_index = None;
    }

    fn toggle_overlap(&mut self) {
        self.state.settings.allow_overlap = !self.state.settings.allow_overlap;
        self.state.save();
    }

    fn set_hotkey(&mut self, target: KeybindTarget, binding: Option<String>) {
        match target {
            KeybindTarget::Sound(id) => {
                let Some(sound) = self.state.sounds.get_mut(&id) else {
                    return;
                };
                sound.hotkey = binding;
            }
            KeybindTarget::Program(action) => action.set_binding(&mut self.state.settings, binding),
        }
        self.state.save();
    }

    fn hotkey_button(&mut self, ui: &mut Ui, target: KeybindTarget, fill: Color32, in_settings: bool) {
        let modifiers = ui.input(|input| input.modifiers);
        if self.keybind_capture.as_ref().is_some_and(|capture| capture.target == target) {
            let mut preview = String::new();
            if modifiers.command || modifiers.ctrl { preview.push_str("Ctrl+"); }
            if modifiers.alt { preview.push_str("Alt+"); }
            if modifiers.shift { preview.push_str("Shift+"); }
            preview.push_str("…");
            ui.label(egui::RichText::new(preview).strong());
            return;
        }

        let binding = match target {
            KeybindTarget::Sound(id) => self.state.sounds.get(&id).and_then(|sound| sound.hotkey.as_deref()),
            KeybindTarget::Program(action) => action.binding(&self.state.settings).as_deref(),
        };
        let text = match binding {
            Some(binding) => format!("⌨ {binding}"),
            None => "➕ Key".to_owned(),
        };
        let response = ui.add(egui::Button::new(text).fill(fill));
        if response.clicked() {
            self.keybind_capture = Some(KeybindCapture {
                target,
                in_settings,
                ctrl: modifiers.command || modifiers.ctrl,
                shift: modifiers.shift,
                alt: modifiers.alt,
            });
        } else if response.secondary_clicked() {
            self.set_hotkey(target, None);
        }
        response.on_hover_text("LMB to assign hotkey, RMB to remove");
    }

    fn render_hotkey_settings(&mut self, ui: &mut Ui, fill: Color32) {
        ui.heading("Program hotkeys");
        egui::Grid::new("program_hotkeys").show(ui, |ui| {
            for action in ProgramHotkey::ALL {
                ui.label(action.label());
                self.hotkey_button(ui, KeybindTarget::Program(action), fill, true);
                ui.end_row();
            }
            ui.label("Select visible sounds");
            ui.label("Ctrl+A");
            ui.end_row();
            ui.label("Deselect sounds");
            ui.label("Ctrl+Shift+A");
            ui.end_row();
        });

        ui.separator();
        ui.heading("Sound hotkeys");
        let mut bound = self.state.sounds.values()
            .filter(|sound| sound.hotkey.as_deref().is_some_and(|key| !key.is_empty()))
            .map(|sound| (sound.name.clone(), sound.id))
            .collect::<Vec<_>>();
        bound.sort_unstable();
        if bound.is_empty() {
            ui.label("No sound hotkeys assigned");
            return;
        }
        egui::ScrollArea::vertical().id_source("sound_hotkeys_scroll").max_height(350.0).show(ui, |ui| {
            egui::Grid::new("sound_hotkeys").show(ui, |ui| {
                for (name, id) in bound {
                    ui.label(name);
                    ui.push_id(id, |ui| {
                        self.hotkey_button(ui, KeybindTarget::Sound(id), fill, true);
                    });
                    ui.end_row();
                }
            });
        });
    }

    fn handle_program_hotkey(&mut self, action: ProgramHotkey) {
        match action {
            ProgramHotkey::StopAll => self.audio.stop_all(),
            ProgramHotkey::ClearQueue => self.clear_queue(),
            ProgramHotkey::StopPlaying => self.audio.stop_playing(&self.state),
            ProgramHotkey::Overlap => self.toggle_overlap(),
        }
    }

    pub fn render_ui(&mut self, ctx: &Context) {
        self.apply_custom_theme(ctx);
        self.process_download_messages();

        let mut save_needed = false;
        while let Ok((id, dur)) = self.metadata_rx.try_recv() {
            if let Some(sound) = self.state.sounds.get_mut(&id) {
                sound.duration_secs = dur;
                save_needed = true;
            }
        }
        if save_needed {
            self.state.save();
        }

        self.audio.clean_dead_sinks(&self.state);
        if self.error_message.is_none() {
            self.error_message = self.audio.take_seek_error();
        }

        let btn_normal = self.color_from_key("Button Normal", [48, 52, 70]);

        // ── TOP TOOLBAR ──────────────────────────────────────────────────────
        egui::TopBottomPanel::top("toolbar").show(ctx, |ui| {
            ui.horizontal(|ui| {
                if ui.add(egui::Button::new("➕ Add Sound").fill(btn_normal)).clicked() {
                    if let Some(paths) = rfd::FileDialog::new()
                        .set_title("Select sound files")
                        .add_filter("Audio", SUPPORTED_EXTENSIONS)
                        .pick_files()
                    {
                        let valid_paths: Vec<PathBuf> = paths.into_iter().filter(|p| Self::is_audio_file(p)).collect();
                        if !valid_paths.is_empty() {
                            let mut format_selection = BTreeMap::new();
                            for p in &valid_paths {
                                if let Some(ext) = p.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()) {
                                    format_selection.insert(ext, true);
                                }
                            }
                            self.pending_import = Some(ImportRequest {
                                source_label: format!("{} file(s) selected", valid_paths.len()),
                                source_path: None,
                                audio_paths: valid_paths,
                                format_selection,
                            });
                        }
                    }
                }

                if ui.add(egui::Button::new("📁 Add Folder").fill(btn_normal)).clicked() {
                    if let Some(folder_path) = rfd::FileDialog::new()
                        .set_title("Select folder with sounds")
                        .pick_folder()
                    {
                        let mut audio_paths = Vec::new();
                        Self::collect_audio_files(&folder_path, &mut audio_paths);

                        if !audio_paths.is_empty() {
                            let mut format_selection = BTreeMap::new();
                            for p in &audio_paths {
                                if let Some(ext) = p.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()) {
                                    format_selection.insert(ext, true);
                                }
                            }

                            self.pending_import = Some(ImportRequest {
                                source_label: folder_path.display().to_string(),
                                source_path: Some(folder_path),
                                audio_paths,
                                format_selection,
                            });
                        }
                    }
                }

                ui.separator();
                ui.label("Mode:");
                
                let mut mode_changed = false;
                egui::ComboBox::from_id_source("routing_mode")
                    .selected_text(match self.state.settings.routing_mode {
                        RoutingMode::VirtualMic => "Virtual Mic",
                        RoutingMode::DirectTarget => "Direct Target",
                    })
                    .show_ui(ui, |ui| {
                        mode_changed |= ui.selectable_value(
                            &mut self.state.settings.routing_mode,
                            RoutingMode::VirtualMic,
                            "Virtual Mic"
                        ).changed();
                        mode_changed |= ui.selectable_value(
                            &mut self.state.settings.routing_mode,
                            RoutingMode::DirectTarget,
                            "Direct Target"
                        ).changed();
                    });

                let mut targets_changed = false;
                if self.state.settings.routing_mode == RoutingMode::DirectTarget {
                    ui.menu_button("Select Target Apps", |ui| {
                        let active_targets = crate::pipewire_routing::list_active_targets();
                        for target in active_targets {
                            let mut is_selected = self.state.settings.direct_targets.contains(&target.display_name);
                            if ui.checkbox(&mut is_selected, &target.display_name).changed() {
                                if is_selected {
                                    self.state.settings.direct_targets.push(target.display_name.clone());
                                } else {
                                    self.state.settings.direct_targets.retain(|t| t != &target.display_name);
                                }
                                targets_changed = true;
                            }
                        }
                    });
                }

                if mode_changed || targets_changed {
                    self.audio.update_routing(
                        self.state.settings.routing_mode.clone(),
                        self.state.settings.direct_targets.clone(),
                    );
                    if mode_changed {
                        if self.state.settings.routing_mode == RoutingMode::DirectTarget {
                            self.state.settings.mic_loopback_enabled = false;
                            if self.mic_loopback_active {
                                pulse_devices::set_mic_loopback(false, &self.state.settings.mic_loopback_source);
                            }
                        }
                        self.sync_mic_channel();
                    }
                    self.state.save();
                }

                if self.state.settings.routing_mode == RoutingMode::VirtualMic {
                    ui.separator();
                    ui.label("Mix voice in:");
                    let loopback_label = Self::device_label(
                        &self.input_devices,
                        &self.state.settings.mic_loopback_source,
                    )
                    .to_string();
                    
                    let mut loopback_source_changed = false;
                    egui::ComboBox::from_id_source("top_loopback_source")
                        .selected_text(loopback_label)
                        .show_ui(ui, |ui| {
                            loopback_source_changed |= ui.selectable_value(
                                &mut self.state.settings.mic_loopback_source,
                                crate::audio::DEFAULT_DEVICE.to_string(),
                                "Default",
                            ).changed();
                            for dev in self.input_devices.iter().filter(|d| d.kind != DeviceKind::Monitor) {
                                loopback_source_changed |= ui.selectable_value(
                                    &mut self.state.settings.mic_loopback_source,
                                    dev.name.clone(),
                                    &dev.description,
                                ).changed();
                            }
                        });

                    if loopback_source_changed {
                        if self.mic_loopback_active {
                            let ok = pulse_devices::set_mic_loopback(
                                true,
                                &self.state.settings.mic_loopback_source,
                            );
                            if !ok {
                                self.error_message = Some("Couldn't update voice loopback source.".to_string());
                            }
                        }
                        self.state.save();
                    }

                    let loopback_text = if self.mic_loopback_active {
                        "🔁 ON"
                    } else {
                        "🔁 OFF"
                    };
                    if ui.selectable_label(self.mic_loopback_active, loopback_text)
                        .on_hover_text("Mixes your real microphone into the mic channel.")
                        .clicked()
                    {
                        let new_state = !self.mic_loopback_active;
                        let ok = pulse_devices::set_mic_loopback(
                            new_state,
                            &self.state.settings.mic_loopback_source,
                        );
                        if ok {
                            self.state.settings.mic_loopback_enabled = new_state;
                            self.state.save();
                            self.refresh_mic_channel_status();
                        } else {
                            self.error_message = Some(
                                "Couldn't toggle voice loopback.".to_string(),
                            );
                        }
                    }
                }

                ui.separator();
                
                ui.label("Global Vol:");
                let mut global_vol_changed = false;
                
                ui.label("🎧");
                let hp_slider = ui.add_sized(
                    [65.0, 16.0],
                    egui::Slider::new(&mut self.state.settings.global_volume_playback, 0.0..=2.0)
                        .custom_formatter(|v, _| format!("{:.0}%", v * 100.0))
                );
                if hp_slider.changed() {
                    global_vol_changed = true;
                }
                if hp_slider.secondary_clicked() {
                    self.state.settings.global_volume_playback = 1.0;
                    global_vol_changed = true;
                }
                hp_slider.on_hover_text("RMB to reset to 100%");

                ui.label("🔊");
                let mic_slider = ui.add_sized(
                    [65.0, 16.0],
                    egui::Slider::new(&mut self.state.settings.global_volume_out, 0.0..=2.0)
                        .custom_formatter(|v, _| format!("{:.0}%", v * 100.0))
                );
                if mic_slider.changed() {
                    global_vol_changed = true;
                }
                if mic_slider.secondary_clicked() {
                    self.state.settings.global_volume_out = 1.0;
                    global_vol_changed = true;
                }
                mic_slider.on_hover_text("RMB to reset to 100%");

                if global_vol_changed {
                    self.state.save();
                    for (id, s) in &self.state.sounds {
                        if s.use_global_volume {
                            self.audio.update_live_volume(*id, self.state.settings.global_volume_playback, self.state.settings.global_volume_out);
                        }
                    }
                }

                ui.separator();
                if ui.add(egui::Button::new("⚙ Settings").fill(btn_normal)).clicked() {
                    self.show_settings = !self.show_settings;
                }
            });
        });

        // ── RIGHT PANEL: Categories + Playback ──────────────────────────────
        let panel_frame = egui::Frame::side_top_panel(&ctx.style());
        let min_content_width = (f32::from(*RIGHT_PANEL_WIDTH_RANGE.start()) - panel_frame.inner_margin.sum().x).max(0.0);
        let right_panel = egui::SidePanel::right("folders")
            .frame(panel_frame)
            .resizable(true)
            .default_width(f32::from(self.state.settings.right_panel_width()))
            .width_range(min_content_width..=f32::from(*RIGHT_PANEL_WIDTH_RANGE.end()))
            .show(ctx, |ui| {
                let bounds = ui.available_rect_before_wrap();
                ui.set_min_width(bounds.width());
                // Clip rows that don't fit without letting them widen the panel.
                let mut content = ui.child_ui(bounds, *ui.layout());
                content.set_clip_rect(bounds.intersect(ui.clip_rect()));
                content.style_mut().wrap = Some(false);
                let ui = &mut content;
                let active_snapshot = {
                    if let Ok(active) = self.audio.active_sounds.lock() {
                        active.iter().map(|s| {
                            let is_paused = s.sinks[0].is_paused.load(Ordering::Relaxed);
                            let is_looping = s.sinks[0].is_looping.load(Ordering::Relaxed);
                            let (progress_secs, can_seek) = s.timeline_position();
                            (s.play_id, s.name.clone(), is_paused, is_looping, progress_secs, s.duration_secs(), can_seek, s.starting())
                        }).collect::<Vec<_>>()
                    } else {
                        Vec::new()
                    }
                };
                
                let queued_snapshot: Vec<QueueItem> = {
                    if let Ok(queue) = self.audio.pending_queue.lock() {
                        queue.clone()
                    } else {
                        Vec::new()
                    }
                };

                let total_height = ui.available_height();
                let mut action_clear_missing_folder: Option<Option<Uuid>> = None;

                egui::ScrollArea::vertical()
                    .id_source("folders_scroll")
                    .max_height(total_height * 0.35)
                    .show(ui, |ui| {
                        let all_sounds_btn =
                            ui.selectable_label(self.state.active_folder.is_none(), "📁 All Sounds");
                        if all_sounds_btn.clicked() {
                            self.state.active_folder = None;
                        }
                        if all_sounds_btn.secondary_clicked() {
                            self.refresh_file_statuses(None);
                        }
                        all_sounds_btn.context_menu(|ui| {
                            let missing_cnt = self.get_missing_sounds_count(None);
                            if missing_cnt > 0 {
                                if ui.button(format!("Clear missing files ({missing_cnt})")).clicked() {
                                    action_clear_missing_folder = Some(None);
                                    ui.close_menu();
                                }
                                ui.separator();
                            }
                            if ui.button("Clear all sounds").clicked() {
                                self.show_clear_all_confirm = true;
                                ui.close_menu();
                            }
                        });

                        ui.separator();

                        let mut folder_rows = Vec::new();
                        let mut sounds_drop = None;

                        for idx in 0..self.state.folders.len() {
                            let folder_id = self.state.folders[idx].id;
                            let folder_name = self.state.folders[idx].name.clone();
                            let is_selected = self.state.active_folder == Some(folder_id);
                            let response = folder_label(ui, folder_id, &folder_name, is_selected);
                            folder_rows.push(response.rect);

                            if response.clicked() {
                                self.state.active_folder = Some(folder_id);
                            }

                            if ctx.input(|input| input.pointer.button_released(egui::PointerButton::Primary)) {
                                if let Some(ids) = response.dnd_hover_payload::<Vec<Uuid>>() {
                                    sounds_drop = Some((folder_id, ids));
                                }
                            }

                            if response.secondary_clicked() {
                                self.refresh_file_statuses(Some(folder_id));
                            }

                            response.context_menu(|ui| {
                                let missing_cnt = self.get_missing_sounds_count(Some(folder_id));
                                if missing_cnt > 0 {
                                    if ui.button(format!("Clear missing files ({missing_cnt})")).clicked() {
                                        action_clear_missing_folder = Some(Some(folder_id));
                                        ui.close_menu();
                                    }
                                    ui.separator();
                                }
                                if ui.button("Delete folder").clicked() {
                                    self.confirm_action =
                                        Some(PendingAction::DeleteFolder(folder_id));
                                    ui.close_menu();
                                }
                            });
                        }

                        if let Some((folder_id, insertion)) = folder_drop(ui, &folder_rows) {
                            if self.state.move_folder(folder_id, insertion) {
                                self.state.save();
                            }
                        }

                        if let Some((folder_id, sound_ids)) = sounds_drop {
                            egui::DragAndDrop::clear_payload(ctx);
                            if let Some(folder) = self.state.folders.iter_mut().find(|folder| folder.id == folder_id) {
                                for id in sound_ids.iter() {
                                    if !folder.sound_ids.contains(id) {
                                        folder.sound_ids.push(*id);
                                    }
                                }
                                self.state.save();
                                self.selected_sounds.clear();
                            }
                        }

                        let remaining_rect = ui.available_rect_before_wrap();
                        let empty_space_resp = ui.interact(
                            remaining_rect,
                            ui.id().with("empty_space"),
                            egui::Sense::click(),
                        );
                        empty_space_resp.context_menu(|ui| {
                            if ui.button("Create new folder").clicked() {
                                self.show_new_folder_dialog = true;
                                ui.close_menu();
                            }
                        });
                    });

                if let Some(target_scope) = action_clear_missing_folder {
                    self.clear_missing_sounds_in_scope(target_scope);
                }

                ui.separator();

                egui::ScrollArea::vertical().id_source("playback_scroll").show(ui, |ui| {
                    ui.add_space(2.0);
                    
                    ui.horizontal(|ui| {
                        let overlap_text = if self.state.settings.allow_overlap {
                            "🎵 Overlap: ON"
                        } else {
                            "🎵 Overlap: OFF"
                        };
                        if ui.selectable_label(self.state.settings.allow_overlap, overlap_text)
                            .on_hover_text("ON: sounds can play on top of each other. OFF: starting a sound stops all others.")
                            .clicked()
                        {
                            self.toggle_overlap();
                        }

                        if !self.state.settings.allow_overlap {
                            if ui.checkbox(&mut self.state.settings.queue_sounds, "Queue")
                                .on_hover_text("Queue sounds sequentially instead of replacing")
                                .changed()
                            {
                                self.state.save();
                            }
                        }
                    });
                    
                    ui.separator();

                    ui.horizontal(|ui| {
                        ui.heading("Playback");
                        
                        if ui.add(egui::Button::new("⏹ Stop").fill(btn_normal)).clicked() {
                            self.audio.stop_all();
                        }

                        self.hotkey_button(ui, KeybindTarget::Program(ProgramHotkey::StopAll), btn_normal, false);
                    });
                        
                    ui.separator();

                    if active_snapshot.is_empty() && queued_snapshot.is_empty() {
                        ui.label("Nothing playing");
                    } else {
                        let mut to_stop: Option<Uuid> = None;
                        let mut to_pause: Option<Uuid> = None;
                        let mut to_loop: Option<Uuid> = None;
                        let mut to_seek = None;

                        for (play_id, name, is_paused, is_looping, progress_secs, duration, can_seek, starting) in &active_snapshot {
                            ui.group(|ui| {
                                ui.set_width(ui.available_width());
                                ui.horizontal(|ui| {
                                    if ui.add_sized([22.0, 22.0], egui::Button::new("X").fill(btn_normal)).clicked() {
                                        to_stop = Some(*play_id);
                                    }
                                    
                                    let pause_icon = if *is_paused { "▶" } else { "⏸" };
                                    if ui.add_sized([22.0, 22.0], egui::Button::new(pause_icon).fill(btn_normal)).clicked() {
                                        to_pause = Some(*play_id);
                                    }
                                    
                                    let btn_act = self.color_from_key("Button Active", [78, 86, 116]);
                                    let text_col = self.color_from_key("Text", [230, 230, 240]);
                                    let loop_color = if *is_looping { btn_act } else { text_col };
                                    if ui.add_sized([22.0, 22.0], egui::Button::new(egui::RichText::new("🔁").color(loop_color)).fill(btn_normal)).on_hover_text("Loop sound").clicked() {
                                        to_loop = Some(*play_id);
                                    }

                                    ui.add(
                                        egui::Label::new(egui::RichText::new(name).strong())
                                        .truncate(true)
                                    );
                                });

                                if *starting {
                                    ui.label("Starting…");
                                } else if let Some(seconds) = playback_timeline(ui, *play_id, *progress_secs, *duration, *can_seek) {
                                    to_seek = Some((*play_id, seconds));
                                }
                            });
                            ui.add_space(2.0);
                        }

                        if !queued_snapshot.is_empty() {
                            ui.separator();
                            ui.horizontal(|ui| {
                                ui.label(egui::RichText::new(format!("Queue ({})", queued_snapshot.len())).strong());
                                
                                if ui.small_button("Clear").on_hover_text("Clear entire queue").clicked() {
                                    self.clear_queue();
                                }
                            });

                            let mut reordered_queue = queued_snapshot.clone();
                            let mut queue_modified = false;
                            let mut delete_queue_id: Option<Uuid> = None;

                            let card_bg = self.color_from_key("Card Background", [42, 42, 56]);
                            let card_selected = self.color_from_key("Card Selected", [60, 80, 130]);

                            for (idx, q_item) in queued_snapshot.iter().enumerate() {
                                let is_selected = self.selected_queue_id == Some(q_item.queue_id);
                                let is_being_dragged = self.dragged_queue_index == Some(idx);
                                
                                let frame_color = if is_being_dragged {
                                    card_selected.linear_multiply(1.2)
                                } else if is_selected {
                                    card_selected
                                } else {
                                    card_bg
                                };

                                let frame = egui::Frame::none()
                                    .fill(frame_color)
                                    .inner_margin(4.0)
                                    .rounding(4.0);

                                ui.push_id(("queue_card", q_item.queue_id), |ui| {
                                    frame.show(ui, |ui| {
                                        ui.style_mut().interaction.selectable_labels = false;
                                        ui.set_width(ui.available_width());

                                        let full_row_rect = ui.available_rect_before_wrap();
                                        let bg_resp = ui.interact(
                                            full_row_rect,
                                            ui.id().with("queue_bg_interact"),
                                            egui::Sense::click_and_drag(),
                                        );

                                        if bg_resp.drag_started() {
                                            self.dragged_queue_index = Some(idx);
                                            self.selected_queue_id = Some(q_item.queue_id);
                                        }

                                        if bg_resp.hovered() {
                                            if let Some(from_idx) = self.dragged_queue_index {
                                                if from_idx != idx {
                                                    let item = reordered_queue.remove(from_idx);
                                                    reordered_queue.insert(idx, item);
                                                    self.dragged_queue_index = Some(idx);
                                                    queue_modified = true;
                                                }
                                            }
                                        }

                                        if bg_resp.clicked() {
                                            if self.selected_queue_id == Some(q_item.queue_id) {
                                                self.selected_queue_id = None;
                                            } else {
                                                self.selected_queue_id = Some(q_item.queue_id);
                                            }
                                        }

                                        ui.horizontal(|ui| {
                                            let del_resp = ui.add_sized(
                                                [20.0, 20.0],
                                                egui::Button::new("X").fill(btn_normal)
                                            );
                                            if del_resp.clicked() {
                                                delete_queue_id = Some(q_item.queue_id);
                                            }

                                            ui.label("☰");

                                            let text_label = format!("{}. {}", idx + 1, &q_item.name);
                                            ui.add(
                                                egui::Label::new(egui::RichText::new(text_label).strong())
                                                .truncate(true)
                                            );
                                        });
                                    });
                                });
                                ui.add_space(2.0);
                            }

                            if self.dragged_queue_index.is_some() {
                                ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
                                if let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) {
                                    egui::Area::new(egui::Id::new("queue_drag_tooltip"))
                                        .fixed_pos(pos + egui::vec2(15.0, 15.0))
                                        .order(egui::Order::Tooltip)
                                        .show(ctx, |ui| {
                                            egui::Frame::popup(ui.style()).show(ui, |ui| {
                                                ui.label("📦 Moving in queue");
                                            });
                                        });
                                }
                            }

                            if ctx.input(|i| i.pointer.any_released()) {
                                self.dragged_queue_index = None;
                            }

                            if let Some(del_id) = delete_queue_id {
                                reordered_queue.retain(|q| q.queue_id != del_id);
                                if self.selected_queue_id == Some(del_id) {
                                    self.selected_queue_id = None;
                                }
                                queue_modified = true;
                            }

                            if queue_modified {
                                if let Ok(mut queue) = self.audio.pending_queue.lock() {
                                    *queue = reordered_queue;
                                }
                            }
                        }

                        if let Some(pid) = to_stop {
                            self.audio.stop_sound(pid, &self.state);
                        }
                        if let Some(pid) = to_pause {
                            self.audio.toggle_pause(pid);
                        }
                        if let Some(pid) = to_loop {
                            self.audio.toggle_loop(pid);
                        }
                        if let Some((pid, seconds)) = to_seek {
                            self.audio.seek(pid, seconds);
                        }
                    }
                });
            });
        let current_right_panel_width = right_panel.response.rect.width().round() as u16;

        // ── CENTRAL PANEL: Sound Grid ────────────────────────────────────────
        egui::CentralPanel::default().show(ctx, |ui| {
            ui.horizontal(|ui| {
                ui.label("🔍");
                ui.add(egui::TextEdit::singleline(&mut self.search_query).desired_width(100.0));

                ui.separator();
                
                let dl_btn_text = if self.active_download_id.is_some() {
                    "⬇ Downloads (⏳ In Progress)"
                } else if !self.download_tasks.is_empty() {
                    "⬇ Downloads (Queue)"
                } else {
                    "⬇ Downloads"
                };

                if ui.add(egui::Button::new(dl_btn_text).fill(btn_normal)).clicked() {
                    self.show_download_window = !self.show_download_window;
                }

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    egui::ComboBox::from_id_source("sort_order")
                        .selected_text(match self.sort_order {
                            SortOrder::TimeDesc => "Time (Newest)",
                            SortOrder::TimeAsc => "Time (Oldest)",
                            SortOrder::AlphaAsc => "A-Z",
                            SortOrder::AlphaDesc => "Z-A",
                        })
                        .show_ui(ui, |ui| {
                            ui.selectable_value(&mut self.sort_order, SortOrder::TimeDesc, "Time (Newest)");
                            ui.selectable_value(&mut self.sort_order, SortOrder::TimeAsc, "Time (Oldest)");
                            ui.selectable_value(&mut self.sort_order, SortOrder::AlphaAsc, "A-Z");
                            ui.selectable_value(&mut self.sort_order, SortOrder::AlphaDesc, "Z-A");
                        });
                });
            });
            ui.separator();

            let mut sound_ids_to_render: Vec<Uuid> = {
                let mut seen = std::collections::HashSet::new();

                match self.state.active_folder {
                    None => self
                        .state
                        .sounds
                        .keys()
                        .cloned()
                        .filter(|id| seen.insert(*id))
                        .collect(),
                    Some(f_id) => self
                        .state
                        .folders
                        .iter()
                        .find(|f| f.id == f_id)
                        .map(|f| {
                            f.sound_ids
                                .iter()
                                .cloned()
                                .filter(|id| seen.insert(*id))
                                .collect()
                        })
                        .unwrap_or_default(),
                }
            };

            if !self.search_query.is_empty() {
                let q = self.search_query.to_lowercase();
                sound_ids_to_render.retain(|id| {
                    self.state.sounds.get(id).map_or(false, |s| s.name.to_lowercase().contains(&q))
                });
            }

            sound_ids_to_render.sort_by(|a, b| {
                let s_a = self.state.sounds.get(a);
                let s_b = self.state.sounds.get(b);
                if let (Some(sa), Some(sb)) = (s_a, s_b) {
                    match self.sort_order {
                        SortOrder::TimeAsc => sa.time_added.cmp(&sb.time_added),
                        SortOrder::TimeDesc => sb.time_added.cmp(&sa.time_added),
                        SortOrder::AlphaAsc => sa.name.chars().flat_map(|c| c.to_lowercase()).cmp(sb.name.chars().flat_map(|c| c.to_lowercase())),
                        SortOrder::AlphaDesc => sb.name.chars().flat_map(|c| c.to_lowercase()).cmp(sa.name.chars().flat_map(|c| c.to_lowercase())),
                    }
                } else {
                    std::cmp::Ordering::Equal
                }
            });

            if ctx.input(|i| i.modifiers.command || i.modifiers.ctrl) {
                if ctx.input(|i| i.key_pressed(egui::Key::A)) {
                    if ctx.input(|i| i.modifiers.shift) {
                        self.selected_sounds.clear();
                    } else {
                        self.selected_sounds = sound_ids_to_render.iter().cloned().collect();
                    }
                }
            }

            let card_colors = CardColors {
                bg: self.color_from_key("Card Background", [42, 42, 56]),
                selected: self.color_from_key("Card Selected", [60, 80, 130]),
                missing: self.color_from_key("Card Missing File", [100, 60, 60]),
                missing_selected: self.color_from_key("Card Missing Selected", [140, 50, 70]),
                btn_normal: self.color_from_key("Button Normal", [48, 52, 70]),
            };

            let inner_card_width = 320.0;
            let frame_margin = 8.0;
            let outer_card_width = inner_card_width + frame_margin;
            let horizontal_spacing = 10.0;
            let scrollbar_margin = 20.0;

            let available_width = (ui.available_width() - scrollbar_margin).max(1.0);

            let columns = (((available_width + horizontal_spacing) / (outer_card_width + horizontal_spacing)).floor() as usize).max(1);
            let total_rows = (sound_ids_to_render.len() + columns - 1) / columns;

            let effective_card_width = if columns == 1 {
                (available_width - frame_margin).clamp(150.0, inner_card_width)
            } else {
                inner_card_width
            };

            let mut sounds_to_update: Vec<SoundEntry> = Vec::new();

            ui.spacing_mut().item_spacing.y = 8.0;
            let row_height = 62.0;

            egui::ScrollArea::vertical().show_rows(
                ui,
                row_height,
                total_rows,
                |ui, row_range| {
                    for row_idx in row_range {
                        let start_idx = row_idx * columns;
                        let end_idx = (start_idx + columns).min(sound_ids_to_render.len());
                        let chunk = &sound_ids_to_render[start_idx..end_idx];

                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = horizontal_spacing;
                            for id in chunk {
                                if let Some(mut sound) = self.state.sounds.remove(id) {
                                    let modified = self.render_sound_widget(
                                        ui,
                                        &mut sound,
                                        ctx,
                                        &sound_ids_to_render,
                                        &card_colors,
                                        effective_card_width,
                                    );
                                    if modified {
                                        sounds_to_update.push(sound);
                                    } else {
                                        self.state.sounds.insert(*id, sound);
                                    }
                                }
                            }
                        });
                    }
                },
            );

            if !sounds_to_update.is_empty() {
                for sound in sounds_to_update {
                    self.state.sounds.insert(sound.id, sound);
                }
                self.state.save();
            }
        });

        // ── DOWNLOAD MANAGER WINDOW ─────────────────────────────────────────
        if self.show_download_window {
            let mut open = self.show_download_window;

            egui::Window::new("⬇ Download Manager (yt-dlp)")
                .default_width(580.0)
                .min_width(450.0)
                .resizable(true)
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.label(egui::RichText::new("Download Options").strong());

                    let mut flags_changed = false;

                    ui.horizontal(|ui| {
                        ui.label("URL:");
                        let url_resp = ui.add(
                            egui::TextEdit::singleline(&mut self.download_url)
                                .desired_width(ui.available_width())
                                .hint_text("https://www.youtube.com/watch?..."),
                        );
                        if url_resp.changed() {
                            flags_changed = true;
                        }
                    });

                    ui.horizontal(|ui| {
                        if ui.checkbox(&mut self.download_audio_only, "Audio only (-x)").changed() {
                            flags_changed = true;
                        }
                        if ui.checkbox(&mut self.download_embed_thumb, "Embed thumbnail").changed() {
                            flags_changed = true;
                        }
                        if ui.checkbox(&mut self.download_is_playlist, "Playlist").changed() {
                            flags_changed = true;
                        }
                        if ui.checkbox(&mut self.download_custom_length, "Custom duration").changed() {
                            flags_changed = true;
                        }
                    });

                    if self.download_custom_length {
                        ui.horizontal(|ui| {
                            ui.label("From (sec/HH:MM:SS):");
                            if ui.add(egui::TextEdit::singleline(&mut self.download_time_from).desired_width(60.0)).changed() {
                                flags_changed = true;
                            }
                            ui.label("To:");
                            if ui.add(egui::TextEdit::singleline(&mut self.download_time_to).desired_width(60.0)).changed() {
                                flags_changed = true;
                            }
                        });
                    }

                    if ui.checkbox(&mut self.download_use_default_path, "Default download path").changed() {
                        flags_changed = true;
                    }

                    if !self.download_use_default_path {
                        ui.horizontal(|ui| {
                            ui.label("Custom path:");
                            let path_str = self
                                .download_custom_path
                                .as_ref()
                                .map(|p| p.display().to_string())
                                .unwrap_or_else(|| "Not chosen".to_string());
                            ui.label(path_str);
                            if ui.button("Choose folder").clicked() {
                                if let Some(path) = rfd::FileDialog::new().pick_folder() {
                                    self.download_custom_path = Some(path);
                                    flags_changed = true;
                                }
                            }
                        });
                    }

                    ui.checkbox(
                        &mut self.download_auto_import,
                        "📥 Auto-import to current folder after download",
                    );

                    if flags_changed {
                        self.rebuild_download_cmd();
                    }

                    ui.add_space(4.0);
                    ui.label("Command (editable before adding):");
                    ui.add(
                        egui::TextEdit::multiline(&mut self.download_custom_cmd)
                            .desired_width(ui.available_width())
                            .desired_rows(2),
                    );

                    ui.horizontal(|ui| {
                        if ui.add(egui::Button::new("➕ Add to Queue").fill(btn_normal)).clicked() {
                            let effective_folder = if self.download_use_default_path {
                                self.state.settings.download.folder.clone()
                            } else {
                                self.download_custom_path.clone()
                            };

                            if effective_folder.is_none() {
                                self.error_message = Some("Please select a download folder first!".to_string());
                            } else if !self.download_url.trim().is_empty() {
                                let task = DownloadTask {
                                    id: Uuid::new_v4(),
                                    url: self.download_url.trim().to_string(),
                                    command: self.download_custom_cmd.clone(),
                                    status: DownloadStatus::Queued,
                                    log_output: String::new(),
                                    auto_import: self.download_auto_import,
                                    target_folder: self.state.active_folder,
                                    download_dir: effective_folder,
                                };
                                self.download_tasks.push(task);
                                self.download_url.clear();
                                self.rebuild_download_cmd();
                                self.trigger_next_download();
                            }
                        }

                        if ui.button("🔄 Refresh Command").clicked() {
                            self.rebuild_download_cmd();
                        }
                    });

                    ui.separator();
                    ui.label(egui::RichText::new("Queue & Output Logs").strong());

                    let mut task_to_delete = None;
                    let selected_id = self.selected_task_id;

                    egui::ScrollArea::vertical()
                        .max_height(140.0)
                        .id_source("download_queue_scroll")
                        .show(ui, |ui| {
                            if self.download_tasks.is_empty() {
                                ui.label("Download queue is empty");
                            } else {
                                for task in &self.download_tasks {
                                    let is_selected = selected_id == Some(task.id);
                                    let status_str = match task.status {
                                        DownloadStatus::Queued => "⏳ Queued",
                                        DownloadStatus::Downloading => "🔄 Downloading...",
                                        DownloadStatus::Finished => "✅ Finished",
                                        DownloadStatus::Failed => "❌ Failed",
                                    };

                                    ui.horizontal(|ui| {
                                        if ui.small_button("❌").clicked() {
                                            task_to_delete = Some(task.id);
                                        }

                                        let label_text = format!("{} | {}", status_str, task.url);
                                        if ui.selectable_label(is_selected, label_text).clicked() {
                                            self.selected_task_id = Some(task.id);
                                        }
                                    });
                                }
                            }
                        });

                    if let Some(del_id) = task_to_delete {
                        if Some(del_id) == self.active_download_id {
                            self.kill_active_download();
                        }
                        self.download_tasks.retain(|t| t.id != del_id);
                        if self.selected_task_id == Some(del_id) {
                            self.selected_task_id = None;
                        }
                    }

                    ui.separator();
                    ui.label("Logs for active / selected task:");

                    let display_task = if let Some(sel_id) = self.selected_task_id {
                        self.download_tasks.iter().find(|t| t.id == sel_id)
                    } else if let Some(act_id) = self.active_download_id {
                        self.download_tasks.iter().find(|t| t.id == act_id)
                    } else {
                        self.download_tasks.last()
                    };

                    let log_text = display_task.map(|t| t.log_output.as_str()).unwrap_or("No active logs");

                    egui::ScrollArea::vertical()
                        .max_height(180.0)
                        .id_source("download_logs_scroll")
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            ui.add(
                                egui::TextEdit::multiline(&mut log_text.to_string())
                                    .font(egui::TextStyle::Monospace)
                                    .desired_width(ui.available_width())
                                    .interactive(false),
                            );
                        });
                });

            self.show_download_window = open;
        }

        // ── GENERAL SETTINGS WINDOW ──────────────────────────────────────────
        if self.show_settings {
            let mut want_refresh_devices = false;
            let mut want_refresh_mic_status = false;
            let mut open = self.show_settings;

            egui::Window::new("General Settings")
                .default_width(500.0)
                .min_width(350.0)
                .resizable(true)
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.selectable_value(&mut self.active_settings_tab, 0, "Audio");
                        ui.selectable_value(&mut self.active_settings_tab, 1, "Hotkeys");
                        ui.selectable_value(&mut self.active_settings_tab, 2, "Interface");
                        ui.selectable_value(&mut self.active_settings_tab, 3, "Downloads");
                    });
                    ui.separator();

                    match self.active_settings_tab {
                        0 => {
                            ui.label("Audio devices");

                            if ui.add(egui::Button::new("🔄 Update device list").fill(btn_normal)).clicked() {
                                want_refresh_devices = true;
                            }

                            ui.separator();
                            ui.label("Local sound — only you hear this (headphones/speakers):");
                            
                            let mut out_changed = false;
                            let out_label = Self::device_label(&self.output_devices, &self.state.settings.default_output).to_string();
                            egui::ComboBox::from_id_source("def_out_settings")
                                .selected_text(out_label)
                                .show_ui(ui, |ui| {
                                    out_changed |= ui.selectable_value(
                                        &mut self.state.settings.default_output,
                                        crate::audio::DEFAULT_DEVICE.to_string(),
                                        "Default",
                                    ).changed();
                                    for dev in self.output_devices.iter() {
                                        out_changed |= ui.selectable_value(
                                            &mut self.state.settings.default_output,
                                            dev.name.clone(),
                                            &dev.description,
                                        ).changed();
                                    }
                                });
                            if out_changed {
                                self.state.save();
                            }

                            ui.separator();
                            ui.heading("Virtual microphone");
                            if ui.checkbox(
                                &mut self.state.settings.keep_virtual_mic_in_direct_target,
                                "Keep Nisound_Mic available in Direct Target",
                            ).changed() {
                                self.state.save();
                                want_refresh_mic_status = true;
                            }

                            let status_text = if self.mic_source_exists {
                                "Nisound_Mic is available"
                            } else if self.state.settings.exposes_virtual_mic() {
                                "Nisound_Mic is unavailable"
                            } else {
                                "Nisound_Mic is off in Direct Target"
                            };
                            ui.horizontal(|ui| {
                                ui.label(status_text);
                                if ui.add(egui::Button::new("🔄").fill(btn_normal)).on_hover_text("Refresh status").clicked() {
                                    want_refresh_mic_status = true;
                                }
                            });

                            if self.state.settings.routing_mode == RoutingMode::VirtualMic {
                                ui.label("Select Nisound_Mic as the microphone in the receiving app.");
                                self.virtual_mic_output_setting(ui);
                            }
                        }
                        1 => self.render_hotkey_settings(ui, btn_normal),
                        2 => {
                            ui.horizontal_wrapped(|ui| {
                                ui.label("Right panel width at startup");
                                let mut width = self.state.settings.right_panel_width();
                                if ui.add(egui::DragValue::new(&mut width)
                                    .clamp_range(RIGHT_PANEL_WIDTH_RANGE)
                                    .update_while_editing(false)).changed()
                                {
                                    self.state.settings.right_panel_width = width;
                                    self.state.save();
                                }
                                ui.label(format!("(Default: {}, Current: {current_right_panel_width})", default_right_panel_width()));
                            });
                            ui.separator();

                            ui.horizontal(|ui| {
                                ui.heading("Theme Color Editor");
                                if ui.add(egui::Button::new("↺ Reset to Defaults").fill(btn_normal)).clicked() {
                                    self.state.settings.colors = AppState::default_colors();
                                    self.hex_inputs.clear();
                                    self.state.save();
                                }
                            });
                            ui.separator();

                            let mut changed = false;
                            let mut sorted_keys: Vec<String> = self.state.settings.colors.keys().cloned().collect();
                            sorted_keys.sort();

                            egui::Grid::new("colors_editor_grid")
                                .num_columns(3)
                                .spacing([12.0, 6.0])
                                .show(ui, |ui| {
                                    for key in sorted_keys {
                                        ui.label(&key);
                                        if let Some(color) = self.state.settings.colors.get_mut(&key) {
                                            if ui.color_edit_button_srgb(color).changed() {
                                                changed = true;
                                                self.hex_inputs.insert(key.clone(), rgb_to_hex(*color));
                                            }

                                            let hex_entry = self
                                                .hex_inputs
                                                .entry(key.clone())
                                                .or_insert_with(|| rgb_to_hex(*color));

                                            let response = ui.add_sized([80.0, 20.0], egui::TextEdit::singleline(hex_entry));
                                            if response.changed() {
                                                if let Some(parsed) = hex_to_rgb(hex_entry) {
                                                    *color = parsed;
                                                    changed = true;
                                                }
                                            }
                                        }
                                        ui.end_row();
                                    }
                                });

                            if changed {
                                self.state.save();
                            }
                        }
                        3 => {
                            ui.heading("Download Settings");

                            ui.horizontal(|ui| {
                                ui.label("Folder:");
                                let path_str = self.state.settings.download.folder.as_ref()
                                    .map(|p| p.display().to_string())
                                    .unwrap_or_else(|| "Not chosen".to_string());
                                ui.label(path_str);
                                if ui.button("Choose a folder").clicked() {
                                    if let Some(path) = rfd::FileDialog::new().pick_folder() {
                                        self.state.settings.download.folder = Some(path);
                                        self.state.save();
                                        self.rebuild_download_cmd();
                                    }
                                }
                            });
                            ui.separator();

                            let mut flags_changed = false;
                            flags_changed |= ui.checkbox(&mut self.state.settings.download.audio_only, "Default Audio only (-x)").changed();
                            flags_changed |= ui.checkbox(&mut self.state.settings.download.embed_thumbnail, "Default Embed thumbnail").changed();

                            if flags_changed {
                                self.download_audio_only = self.state.settings.download.audio_only;
                                self.download_embed_thumb = self.state.settings.download.embed_thumbnail;
                                self.state.save();
                                self.rebuild_download_cmd();
                            }
                        }
                        _ => {}
                    }
                });

            self.show_settings = open;
            if want_refresh_devices {
                self.refresh_devices();
                self.refresh_mic_channel_status();
            }
            if want_refresh_mic_status {
                self.sync_mic_channel();
            }
        }
        if (!self.show_settings || self.active_settings_tab != 1)
            && self.keybind_capture.as_ref().is_some_and(|capture| capture.in_settings)
        {
            self.keybind_capture = None;
        }

        self.render_import_prompt(ctx);
        self.render_sound_popup(ctx);
        self.process_deferred_actions(ctx);
    }

    fn process_deferred_actions(&mut self, ctx: &Context) {
        let btn_normal = self.color_from_key("Button Normal", [48, 52, 70]);

        if !self.action_remove_sounds_from_folder.is_empty() {
            if let Some(folder_id) = self.state.active_folder {
                if let Some(f) = self.state.folders.iter_mut().find(|f| f.id == folder_id) {
                    for id in &self.action_remove_sounds_from_folder {
                        f.sound_ids.retain(|s| s != id);
                    }
                    self.state.save();
                }
            }
            self.action_remove_sounds_from_folder.clear();
        }

        if !self.action_delete_sounds.is_empty() {
            for id in &self.action_delete_sounds {
                self.state.sounds.remove(id);
                for f in &mut self.state.folders {
                    f.sound_ids.retain(|s| s != id);
                }
                self.selected_sounds.remove(id);
            }
            self.state.save();
            self.action_delete_sounds.clear();
        }

        if let Some(id) = self.action_delete_folder.take() {
            self.state.folders.retain(|f| f.id != id);
            if self.state.active_folder == Some(id) {
                self.state.active_folder = None;
            }
            self.state.save();
        }

        if let Some(action) = &self.confirm_action {
            let mut open = true;
            let title = match action {
                PendingAction::DeleteSound(_) => "Confirm sound deletion",
                PendingAction::DeleteFolder(_) => "Confirm folder deletion",
                PendingAction::ClearAllSounds => "Confirm clear all",
            };

            egui::Window::new(title)
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.label("Are you sure? This action cannot be undone.");
                    ui.horizontal(|ui| {
                        if ui.add(egui::Button::new("Yes").fill(btn_normal)).clicked() {
                            if let Some(action_to_run) = self.confirm_action.take() {
                                self.execute_action(action_to_run);
                            }
                        }
                        if ui.add(egui::Button::new("Cancel").fill(btn_normal)).clicked() {
                            self.confirm_action = None;
                        }
                    });
                });

            if !open {
                self.confirm_action = None;
            }
        }

        if self.show_new_folder_dialog {
            let mut open = true;
            egui::Window::new("New Category Folder")
                .collapsible(false)
                .resizable(false)
                .anchor(egui::Align2::CENTER_CENTER, [0.0, 0.0])
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.label("Name:");
                        let resp = ui.text_edit_singleline(&mut self.new_folder_name);
                        resp.request_focus();

                        if resp.lost_focus()
                            && ui.input(|i| i.key_pressed(egui::Key::Enter))
                        {
                            if !self.new_folder_name.trim().is_empty() {
                                self.state.folders.push(Folder {
                                    id: Uuid::new_v4(),
                                    name: self.new_folder_name.trim().to_string(),
                                    sound_ids: vec![],
                                });
                                self.state.save();
                            }
                            self.new_folder_name.clear();
                            self.show_new_folder_dialog = false;
                        }
                    });
                    ui.add_space(8.0);
                    ui.horizontal(|ui| {
                        if ui.add(egui::Button::new("Create").fill(btn_normal)).clicked() {
                            if !self.new_folder_name.trim().is_empty() {
                                self.state.folders.push(Folder {
                                    id: Uuid::new_v4(),
                                    name: self.new_folder_name.trim().to_string(),
                                    sound_ids: vec![],
                                });
                                self.state.save();
                            }
                            self.new_folder_name.clear();
                            self.show_new_folder_dialog = false;
                        }
                        if ui.add(egui::Button::new("Cancel").fill(btn_normal)).clicked() {
                            self.show_new_folder_dialog = false;
                            self.new_folder_name.clear();
                        }
                    });
                });
            if !open {
                self.show_new_folder_dialog = false;
                self.new_folder_name.clear();
            }
        }

        let mut clear_error = false;
        if let Some(err) = &self.error_message {
            let mut open = true;
            egui::Window::new("Notice")
                .collapsible(false)
                .resizable(false)
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.label(err);
                    if ui.add(egui::Button::new("OK").fill(btn_normal)).clicked() {
                        clear_error = true;
                    }
                });
            if !open {
                clear_error = true;
            }
        }

        if clear_error {
            self.error_message = None;
        }
    }

    fn render_import_prompt(&mut self, ctx: &Context) {
        let Some(mut request) = self.pending_import.clone() else {
            return;
        };

        let btn_normal = self.color_from_key("Button Normal", [48, 52, 70]);
        let current_folder_label = self.current_folder_label();
        let source_label = request.source_label.clone();
        let total_audio_count = request.audio_paths.len();
        let mut open = true;

        let mut format_counts: BTreeMap<String, usize> = BTreeMap::new();
        for p in &request.audio_paths {
            if let Some(ext) = p.extension().and_then(|e| e.to_str()).map(|e| e.to_ascii_lowercase()) {
                *format_counts.entry(ext).or_insert(0) += 1;
            }
        }

        egui::Window::new("Import folder")
            .collapsible(false)
            .resizable(false)
            .open(&mut open)
            .show(ctx, |ui| {
                ui.label(format!("Folder: {}", source_label));
                ui.label(format!("Audio files found: {}", total_audio_count));
                ui.separator();

                if ui.add(egui::Button::new("Create new folder for these sounds").fill(btn_normal)).clicked() {
                    self.finalize_import(request.clone(), true);
                }

                let add_label = if self.state.active_folder.is_some() {
                    format!("Add to current folder ({})", current_folder_label)
                } else {
                    "Add to All Sounds".to_string()
                };

                if ui.add(egui::Button::new(add_label).fill(btn_normal)).clicked() {
                    self.finalize_import(request.clone(), false);
                }

                ui.separator();
                ui.label("Import selected formats:");

                let mut formats_changed = false;
                let available_width = ui.available_width();
                let col_width = 110.0;
                let cols = ((available_width / col_width).floor() as usize).max(2);

                egui::Grid::new("import_formats_grid")
                    .num_columns(cols)
                    .spacing([12.0, 6.0])
                    .show(ui, |ui| {
                        let mut col = 0;
                        for (ext, count) in &format_counts {
                            let is_checked = request.format_selection.entry(ext.clone()).or_insert(true);
                            let label = format!("{} ({})", ext, count);
                            if ui.checkbox(is_checked, label).changed() {
                                formats_changed = true;
                            }
                            col += 1;
                            if col >= cols {
                                col = 0;
                                ui.end_row();
                            }
                        }
                    });

                if formats_changed {
                    self.pending_import = Some(request.clone());
                }

                ui.separator();

                if ui.add(egui::Button::new("Cancel").fill(btn_normal)).clicked() {
                    self.pending_import = None;
                }
            });

        if !open {
            self.pending_import = None;
        }
    }

    fn finalize_import(&mut self, request: ImportRequest, create_new_folder: bool) {
        let filtered_paths: Vec<PathBuf> = request
            .audio_paths
            .into_iter()
            .filter(|p| {
                p.extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.to_ascii_lowercase())
                    .and_then(|e| request.format_selection.get(&e).copied())
                    .unwrap_or(false)
            })
            .collect();

        if filtered_paths.is_empty() {
            self.pending_import = None;
            return;
        }

        let target_folder = if create_new_folder {
            let folder_name = request
                .source_path
                .as_ref()
                .and_then(|p| p.file_name())
                .map(|name| name.to_string_lossy().into_owned())
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| "Imported Sounds".to_string());

            let folder_id = Uuid::new_v4();
            self.state.folders.push(Folder {
                id: folder_id,
                name: folder_name,
                sound_ids: vec![],
            });
            self.state.active_folder = Some(folder_id);
            Some(folder_id)
        } else {
            self.state.active_folder
        };

        self.import_sound_paths(filtered_paths, target_folder);
        self.pending_import = None;
        self.state.save();
    }

    fn render_sound_popup(&mut self, ctx: &Context) {
        let Some(sound_id) = self.active_sound_popup else {
            return;
        };

        let Some(sound_name) = self.state.sounds.get(&sound_id).map(|s| s.name.clone()) else {
            self.active_sound_popup = None;
            return;
        };

        let btn_normal = self.color_from_key("Button Normal", [48, 52, 70]);
        let btn_active = self.color_from_key("Button Active", [78, 86, 116]);
        let btn_missing = self.color_from_key("Card Missing File", [100, 60, 60]);
        let mut open = true;

        let sound_clone = self.state.sounds.get(&sound_id).cloned();

        if let Some(mut sound) = sound_clone {
            let mut changed = false;

            egui::Window::new(format!("Sound: {}", sound_name))
                .id(egui::Id::new(("sound_popup", sound_id)))
                .min_width(360.0)
                .open(&mut open)
                .show(ctx, |ui| {
                    ui.horizontal(|ui| {
                        ui.selectable_value(&mut self.active_sound_popup_tab, 0, "Settings");
                        ui.selectable_value(&mut self.active_sound_popup_tab, 1, "Edit");
                    });
                    ui.separator();

                    match self.active_sound_popup_tab {
                        0 => {
                            egui::Grid::new("sound_settings_grid")
                                .num_columns(2)
                                .spacing([12.0, 8.0])
                                .striped(true)
                                .show(ui, |ui| {
                                    ui.strong("File path:");
                                    let path_str = sound.path.display().to_string();
                                    ui.add(
                                        egui::Label::new(
                                            egui::RichText::new(Self::truncate_name(&path_str, 40))
                                                .monospace(),
                                        )
                                        .sense(egui::Sense::hover()),
                                    )
                                    .on_hover_text(&path_str);
                                    ui.end_row();

                                    ui.strong("Status:");
                                    if sound.exists {
                                        ui.colored_label(btn_active, "✔ File found");
                                    } else {
                                        ui.colored_label(btn_missing, "✘ File missing");
                                    }
                                    ui.end_row();

                                    ui.strong("Hotkey:");
                                    ui.horizontal(|ui| {
                                        let is_capturing = self.keybind_capture.as_ref()
                                            .map(|k| k.target == KeybindTarget::Sound(sound.id))
                                            .unwrap_or(false);

                                        if is_capturing {
                                            let capture = self.keybind_capture.as_ref().unwrap();
                                            let mut preview = String::new();
                                            if capture.ctrl  { preview.push_str("Ctrl+"); }
                                            if capture.alt   { preview.push_str("Alt+"); }
                                            if capture.shift { preview.push_str("Shift+"); }
                                            preview.push_str("...");

                                            ui.colored_label(Color32::YELLOW, &preview);
                                            ui.label("(press key, Esc to cancel)");

                                            let events = ctx.input(|i| i.events.clone());
                                            let mods = ctx.input(|i| i.modifiers);

                                            if let Some(cap) = self.keybind_capture.as_mut() {
                                                cap.ctrl  = mods.command || mods.ctrl;
                                                cap.alt   = mods.alt;
                                                cap.shift = mods.shift;
                                            }

                                            for e in events {
                                                if let egui::Event::Key { key, pressed: true, .. } = e {
                                                    if key == egui::Key::Escape {
                                                        self.keybind_capture = None;
                                                    } else {
                                                        let cap = self.keybind_capture.take().unwrap();
                                                        let mut combo = String::new();
                                                        if cap.ctrl  { combo.push_str("Ctrl+"); }
                                                        if cap.alt   { combo.push_str("Alt+"); }
                                                        if cap.shift { combo.push_str("Shift+"); }
                                                        combo.push_str(&format!("{:?}", key));
                                                        sound.hotkey = Some(combo);
                                                        changed = true;
                                                    }
                                                }
                                            }
                                        } else {
                                            let btn_text = match &sound.hotkey {
                                                Some(hk) => format!("⌨ {}", hk),
                                                None => "➕Assign hotkey".to_string(),
                                            };
                                            let btn_resp = ui.add(egui::Button::new(&btn_text).fill(btn_normal));
                                            if btn_resp.clicked() {
                                                let mods = ctx.input(|i| i.modifiers);
                                                self.keybind_capture = Some(KeybindCapture {
                                                    target: KeybindTarget::Sound(sound.id),
                                                    in_settings: false,
                                                    ctrl:  mods.command || mods.ctrl,
                                                    alt:   mods.alt,
                                                    shift: mods.shift,
                                                });
                                            } else if btn_resp.secondary_clicked() {
                                                sound.hotkey = None;
                                                changed = true;
                                            }
                                            btn_resp.on_hover_text("LMB to assign hotkey, RMB to remove");
                                        }
                                    });
                                    ui.end_row();

                                    ui.strong("Volume Settings:");
                                    let mut vol_changed = ui.checkbox(&mut sound.use_global_volume, "Use default volume").changed();
                                    ui.end_row();

                                    ui.strong("Volume (Local):");
                                    ui.add_enabled_ui(!sound.use_global_volume, |ui| {
                                        let s = ui.add(egui::Slider::new(&mut sound.volume_playback, 0.0..=2.0).custom_formatter(|v, _| format!("{:.0}%", v * 100.0)).text("local"));
                                        if s.changed() { vol_changed = true; }
                                        if s.secondary_clicked() { sound.volume_playback = 1.0; vol_changed = true; }
                                        s.on_hover_text("RMB to reset to 100%");
                                    });
                                    ui.end_row();

                                    ui.strong("Volume (Mic):");
                                    ui.add_enabled_ui(!sound.use_global_volume, |ui| {
                                        let s = ui.add(egui::Slider::new(&mut sound.volume_out, 0.0..=2.0).custom_formatter(|v, _| format!("{:.0}%", v * 100.0)).text("mic"));
                                        if s.changed() { vol_changed = true; }
                                        if s.secondary_clicked() { sound.volume_out = 1.0; vol_changed = true; }
                                        s.on_hover_text("RMB to reset to 100%");
                                    });
                                    ui.end_row();

                                    if vol_changed {
                                        changed = true;
                                        let v_local = if sound.use_global_volume { self.state.settings.global_volume_playback } else { sound.volume_playback };
                                        let v_mic = if sound.use_global_volume { self.state.settings.global_volume_out } else { sound.volume_out };
                                        self.audio.update_live_volume(sound_id, v_local, v_mic);
                                    }

                                    let mut ch_changed = false;
                                    ui.strong("Local sound:");
                                    ch_changed |= ui.checkbox(&mut sound.headphones_enabled, "enabled").changed();
                                    ui.end_row();

                                    ui.strong("Mic:");
                                    ch_changed |= ui.checkbox(&mut sound.mic_enabled, "enabled").changed();
                                    ui.end_row();

                                    if ch_changed {
                                        changed = true;
                                        self.audio.update_live_channels(sound_id, sound.headphones_enabled, sound.mic_enabled);
                                    }

                                    ui.strong("Channel routing:");
                                    match &sound.custom_channels {
                                        Some(ch) => {
                                            ui.vertical(|ui| {
                                                ui.label(format!("Mic: {}", ch.mic_sink));
                                                ui.label(format!("Out: {}", ch.output_device));
                                            });
                                        }
                                        None => {
                                            ui.label("Default (global settings)");
                                        }
                                    }
                                    ui.end_row();
                                });
                        }
                        1 => {
                            ui.horizontal(|ui| {
                                ui.strong("Name:");
                                changed |= ui.text_edit_singleline(&mut sound.name).changed();
                            });
                            ui.add_space(4.0);
                            ui.label("More editing options coming soon.");
                        }
                        _ => {}
                    }
                });

            if changed {
                self.state.sounds.insert(sound_id, sound);
                self.state.save();
            }
        }

        if !open {
            self.active_sound_popup = None;
        }
    }

    fn import_sound_paths(&mut self, paths: Vec<PathBuf>, target_folder: Option<Uuid>) {
        let mut skipped = 0;
        for path in paths {
            if !path.exists() || !Self::is_audio_file(&path) {
                continue;
            }

            let existing_id = self.state.sounds.iter()
                .find(|(_, s)| s.path == path)
                .map(|(id, _)| *id);

            match existing_id {
                Some(id) => {
                    if let Some(folder_id) = target_folder {
                        if let Some(folder) = self.state.folders.iter_mut().find(|f| f.id == folder_id) {
                            if !folder.sound_ids.contains(&id) {
                                folder.sound_ids.push(id);
                            } else {
                                skipped += 1;
                            }
                        }
                    } else {
                        skipped += 1;
                    }
                }
                None => {
                    let id = Uuid::new_v4();
                    let entry = Self::make_sound_entry(id, path.clone());
                    self.state.sounds.insert(id, entry);
                    let _ = self.metadata_tx.send((id, path));

                    if let Some(folder_id) = target_folder {
                        if let Some(folder) = self.state.folders.iter_mut().find(|f| f.id == folder_id) {
                            if !folder.sound_ids.contains(&id) {
                                folder.sound_ids.push(id);
                            }
                        }
                    }
                }
            }
        }

        if skipped > 0 {
            self.error_message = Some(format!(
                "Skipped {} sound(s) that were already added to this scope.",
                skipped
            ));
        }

        self.state.save();
    }

    fn make_sound_entry(id: Uuid, path: PathBuf) -> SoundEntry {
        let name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();

        SoundEntry {
            id,
            name,
            path,
            hotkey: None,
            volume_out: 1.0,
            volume_playback: 1.0,
            use_global_volume: true,
            mic_enabled: true,
            headphones_enabled: true,
            custom_channels: None,
            duration_secs: None,
            time_added: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
            exists: true,
        }
    }

    fn current_folder_label(&self) -> String {
        self.state
            .active_folder
            .and_then(|id| {
                self.state
                    .folders
                    .iter()
                    .find(|folder| folder.id == id)
                    .map(|folder| folder.name.clone())
            })
            .unwrap_or_else(|| "All Sounds".to_string())
    }

    fn collect_audio_files(dir: &Path, out: &mut Vec<PathBuf>) {
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    Self::collect_audio_files(&path, out);
                } else if Self::is_audio_file(&path) {
                    out.push(path);
                }
            }
        }
    }

    fn is_audio_file(path: &Path) -> bool {
        path.extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| {
                let ext_clean = ext.to_ascii_lowercase();
                SUPPORTED_EXTENSIONS.contains(&ext_clean.as_str())
            })
            .unwrap_or(false)
    }

    fn render_sound_context_menu(
        &mut self,
        ui: &mut egui::Ui,
        s: &mut SoundEntry,
        mod_flag: &mut bool,
    ) {
        ui.label("Shortcut:");
        if s.hotkey.is_some() {
            if ui.button("Clear Shortcut").clicked() {
                s.hotkey = None;
                *mod_flag = true;
                ui.close_menu();
            }
        } else {
            ui.label("No shortcut assigned");
        }
        ui.separator();

        if self.state.active_folder.is_some() {
            if ui.button("Remove from folder").clicked() {
                if self.selected_sounds.contains(&s.id) {
                    self.action_remove_sounds_from_folder =
                        self.selected_sounds.iter().cloned().collect();
                } else {
                    self.action_remove_sounds_from_folder = vec![s.id];
                }
                ui.close_menu();
            }
        }

        if ui.button("Delete (from all sounds)").clicked() {
            let ids = if self.selected_sounds.contains(&s.id) {
                self.selected_sounds.iter().cloned().collect()
            } else {
                vec![s.id]
            };
            self.confirm_action = Some(PendingAction::DeleteSound(ids));
            ui.close_menu();
        }
        ui.separator();

        let mut cfg_changed = false;
        cfg_changed |= ui.checkbox(&mut s.headphones_enabled, "Local Output").changed();
        cfg_changed |= ui.checkbox(&mut s.mic_enabled, "Mic Output").changed();

        if cfg_changed {
            *mod_flag = true;
            self.audio.update_live_channels(s.id, s.headphones_enabled, s.mic_enabled);
        }
        ui.separator();

        let mut vol_changed = ui.checkbox(&mut s.use_global_volume, "Default volume").changed();

        ui.add_enabled_ui(!s.use_global_volume, |ui| {
            ui.label("Volume (Local sound):");
            let hp_s = ui.add(egui::Slider::new(&mut s.volume_playback, 0.0..=2.0).custom_formatter(|v, _| format!("{:.0}%", v * 100.0)));
            if hp_s.changed() { vol_changed = true; }
            if hp_s.secondary_clicked() { s.volume_playback = 1.0; vol_changed = true; }
            hp_s.on_hover_text("RMB to reset to 100%");

            ui.label("Volume (Mic channel):");
            let mic_s = ui.add(egui::Slider::new(&mut s.volume_out, 0.0..=2.0).custom_formatter(|v, _| format!("{:.0}%", v * 100.0)));
            if mic_s.changed() { vol_changed = true; }
            if mic_s.secondary_clicked() { s.volume_out = 1.0; vol_changed = true; }
            mic_s.on_hover_text("RMB to reset to 100%");
        });

        if vol_changed || cfg_changed {
            *mod_flag = true;
            let v_local = if s.use_global_volume { self.state.settings.global_volume_playback } else { s.volume_playback };
            let v_mic = if s.use_global_volume { self.state.settings.global_volume_out } else { s.volume_out };
            self.audio.update_live_volume(s.id, v_local, v_mic);
        }
        ui.separator();

        if ui.button("Settings").clicked() {
            self.active_sound_popup = Some(s.id);
            self.active_sound_popup_tab = 0;
            ui.close_menu();
        }

        if ui.button("Edit").clicked() {
            self.active_sound_popup = Some(s.id);
            self.active_sound_popup_tab = 1;
            ui.close_menu();
        }
    }

    fn render_sound_widget(
        &mut self,
        ui: &mut Ui,
        sound: &mut SoundEntry,
        ctx: &Context,
        all_ids: &[Uuid],
        card_colors: &CardColors,
        card_width: f32,
    ) -> bool {
        let mut sound_changed = false;
        ui.push_id(("sound_card", sound.id), |ui| {
            let is_selected = self.selected_sounds.contains(&sound.id);

            let card_bg = card_colors.bg;
            let card_selected = card_colors.selected;
            let card_missing = card_colors.missing;
            let card_missing_selected = card_colors.missing_selected;
            let btn_normal = card_colors.btn_normal;

            let frame_color = if !sound.exists {
                if is_selected {
                    card_missing_selected
                } else {
                    card_missing
                }
            } else if is_selected {
                card_selected
            } else {
                card_bg
            };

            egui::Frame::none()
                .fill(frame_color)
                .inner_margin(4.0)
                .rounding(4.0)
                .show(ui, |ui| {
                    ui.set_width(card_width);
                    ui.set_height(54.0);

                    let widget_rect = ui.max_rect();
                    let bg_resp = ui.interact(
                        widget_rect,
                        ui.id().with("bg_click"),
                        egui::Sense::click_and_drag(),
                    );

                    if is_selected && bg_resp.drag_started_by(egui::PointerButton::Primary) {
                        bg_resp.dnd_set_drag_payload(self.selected_sounds.iter().copied().collect::<Vec<_>>());
                    }
                    if bg_resp.dragged() && is_selected {
                        ctx.set_cursor_icon(egui::CursorIcon::Grabbing);
                        if let Some(pos) = ctx.input(|i| i.pointer.hover_pos()) {
                            egui::Area::new(egui::Id::new("drag_tooltip"))
                                .fixed_pos(pos + egui::vec2(15.0, 15.0))
                                .order(egui::Order::Tooltip)
                                .show(ctx, |ui| {
                                    egui::Frame::popup(ui.style()).show(ui, |ui| {
                                        ui.label(format!(
                                            "Moving {} sound(s)",
                                            self.selected_sounds.len()
                                        ));
                                    });
                                });
                        }
                    }

                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        let total_height = ui.available_height().max(54.0);

                        // ── PLAY SECTION ──────────────────────────────────────
                        let play_resp = ui
                            .push_id("play_col", |ui| {
                                let (rect, resp) = ui.allocate_exact_size(
                                    egui::Vec2::new(44.0, total_height),
                                    egui::Sense::click(),
                                );
                                ui.allocate_ui_at_rect(rect, |ui| {
                                    ui.with_layout(
                                        egui::Layout::top_down(egui::Align::Center),
                                        |ui| {
                                            ui.add_space((rect.height() - 28.0) / 2.0);
                                            let play_btn = ui.add_sized(
                                                [40.0, 28.0],
                                                egui::Button::new("▶").fill(btn_normal),
                                            );
                                            if play_btn.clicked() {
                                                let ctrl = ctx.input(|i| {
                                                    i.modifiers.command || i.modifiers.ctrl
                                                });
                                                let shift = ctx.input(|i| i.modifiers.shift);
                                                if !ctrl && !shift {
                                                    let (v_local, v_mic) = self.get_effective_volume(sound);
                                                    self.audio.play_sound(
                                                        sound.id,
                                                        &sound.name,
                                                        &sound.path,
                                                        v_local,
                                                        v_mic,
                                                        sound.headphones_enabled,
                                                        sound.mic_enabled,
                                                        &self.state.settings.default_output,
                                                        &self.state.settings.mic_sink,
                                                        self.state.settings.allow_overlap,
                                                        self.state.settings.queue_sounds,
                                                    );
                                                    ctx.request_repaint();
                                                }
                                            }
                                        },
                                    );
                                });
                                resp
                            })
                            .inner;

                        ui.separator();

                        // ── INFO SECTION ──────────────────────────────────────
                        let info_resp = ui
                            .push_id("info_col", |ui| {
                                let (rect, resp) = ui.allocate_exact_size(
                                    egui::Vec2::new(170.0, total_height),
                                    egui::Sense::click(),
                                );
                                ui.allocate_ui_at_rect(rect, |ui| {
                                    ui.with_layout(
                                        egui::Layout::top_down(egui::Align::Min),
                                        |ui| {
                                            ui.style_mut().interaction.selectable_labels = false;
                                            ui.add_space((rect.height() - 32.0) / 2.0);

                                            if sound.exists {
                                                ui.add(
                                                    egui::Label::new(egui::RichText::new(&sound.name).strong())
                                                    .truncate(true)
                                                );

                                                ui.horizontal(|ui| {
                                                    if let Some(secs) = sound.duration_secs {
                                                        ui.label(format!("⏱ {:02}:{:02}", secs / 60, secs % 60));
                                                    } else {
                                                        ui.label("⏱ --:--");
                                                    }

                                                    let is_capturing = self
                                                        .keybind_capture
                                                        .as_ref()
                                                        .map(|k| k.target == KeybindTarget::Sound(sound.id))
                                                        .unwrap_or(false);

                                                    if is_capturing {
                                                        let mods = ctx.input(|i| i.modifiers);
                                                        if let Some(cap) =
                                                            self.keybind_capture.as_mut()
                                                        {
                                                            cap.ctrl = mods.command || mods.ctrl;
                                                            cap.alt = mods.alt;
                                                            cap.shift = mods.shift;
                                                        }

                                                        let cap_ref =
                                                            self.keybind_capture.as_ref().unwrap();
                                                        let mut preview = String::new();
                                                        if cap_ref.ctrl {
                                                            preview.push_str("Ctrl+");
                                                        }
                                                        if cap_ref.alt {
                                                            preview.push_str("Alt+");
                                                        }
                                                        if cap_ref.shift {
                                                            preview.push_str("Shift+");
                                                        }
                                                        preview.push_str("_");

                                                        ui.colored_label(
                                                            Color32::YELLOW,
                                                            preview,
                                                        );

                                                        let events =
                                                            ctx.input(|i| i.events.clone());
                                                        for e in events {
                                                            if let egui::Event::Key {
                                                                key,
                                                                pressed: true,
                                                                ..
                                                            } = e
                                                            {
                                                                if key == egui::Key::Escape {
                                                                    self.keybind_capture = None;
                                                                } else {
                                                                    let cap = self
                                                                        .keybind_capture
                                                                        .take()
                                                                        .unwrap();
                                                                    let mut combo = String::new();
                                                                    if cap.ctrl {
                                                                        combo.push_str("Ctrl+");
                                                                    }
                                                                    if cap.alt {
                                                                        combo.push_str("Alt+");
                                                                    }
                                                                    if cap.shift {
                                                                        combo.push_str("Shift+");
                                                                    }
                                                                    combo.push_str(&format!(
                                                                        "{:?}",
                                                                        key
                                                                    ));
                                                                    sound.hotkey = Some(combo);
                                                                    sound_changed = true;
                                                                }
                                                            }
                                                        }
                                                    } else {
                                                        let btn_text = match &sound.hotkey {
                                                            Some(hk) => format!("⌨ {}", hk),
                                                            None => "➕".to_string(),
                                                        };
                                                        let btn_resp = ui.add(egui::Button::new(&btn_text).fill(btn_normal));
                                                        if btn_resp.clicked() {
                                                            let mods =
                                                                ctx.input(|i| i.modifiers);
                                                            self.keybind_capture =
                                                                Some(KeybindCapture {
                                                                    target: KeybindTarget::Sound(sound.id),
                                                                    in_settings: false,
                                                                    ctrl: mods.command
                                                                        || mods.ctrl,
                                                                    alt: mods.alt,
                                                                    shift: mods.shift,
                                                                });
                                                        } else if btn_resp.secondary_clicked() {
                                                            sound.hotkey = None;
                                                            sound_changed = true;
                                                        }
                                                        btn_resp.on_hover_text("LMB to assign hotkey, RMB to remove");
                                                    }
                                                });
                                            } else {
                                                ui.label(
                                                    egui::RichText::new("⚠️ Missing file")
                                                        .strong()
                                                        .color(Color32::WHITE),
                                                );
                                                ui.label(format!(
                                                    "Path: {}",
                                                    Self::truncate_name(
                                                        sound.path.to_str().unwrap_or(""),
                                                        20
                                                    )
                                                ));
                                            }
                                        },
                                    );
                                });
                                resp
                            })
                            .inner;

                        ui.separator();

                        // ── CHANNELS SECTION ──────────────────────────────────
                        let channels_resp = ui
                            .push_id("channels_col", |ui| {
                                let (rect, resp) = ui.allocate_exact_size(
                                    egui::Vec2::new(60.0, total_height),
                                    egui::Sense::click(),
                                );
                                ui.allocate_ui_at_rect(rect, |ui| {
                                    ui.with_layout(
                                        egui::Layout::top_down(egui::Align::Min),
                                        |ui| {
                                            ui.add_space((rect.height() - 44.0) / 2.0);

                                            let mic_fill = if sound.mic_enabled {
                                                btn_normal
                                            } else {
                                                btn_normal.linear_multiply(0.4)
                                            };

                                            if ui.add_sized([56.0, 20.0], egui::Button::new("🔊 Mic").fill(mic_fill)).clicked() {
                                                let ctrl = ctx.input(|i| {
                                                    i.modifiers.command || i.modifiers.ctrl
                                                });
                                                let shift = ctx.input(|i| i.modifiers.shift);
                                                if !ctrl && !shift {
                                                    let (v_local, v_mic) = self.get_effective_volume(sound);
                                                    self.audio.play_sound(
                                                        sound.id,
                                                        &sound.name,
                                                        &sound.path,
                                                        v_local,
                                                        v_mic,
                                                        false,
                                                        true,
                                                        &self.state.settings.default_output,
                                                        &self.state.settings.mic_sink,
                                                        self.state.settings.allow_overlap,
                                                        self.state.settings.queue_sounds,
                                                    );
                                                    ctx.request_repaint();
                                                }
                                            }

                                            let local_fill = if sound.headphones_enabled {
                                                btn_normal
                                            } else {
                                                btn_normal.linear_multiply(0.4)
                                            };

                                            if ui.add_sized([56.0, 20.0], egui::Button::new("🎧 Local").fill(local_fill)).clicked() {
                                                let ctrl = ctx.input(|i| {
                                                    i.modifiers.command || i.modifiers.ctrl
                                                });
                                                let shift = ctx.input(|i| i.modifiers.shift);
                                                if !ctrl && !shift {
                                                    let (v_local, v_mic) = self.get_effective_volume(sound);
                                                    self.audio.play_sound(
                                                        sound.id,
                                                        &sound.name,
                                                        &sound.path,
                                                        v_local,
                                                        v_mic,
                                                        true,
                                                        false,
                                                        &self.state.settings.default_output,
                                                        &self.state.settings.mic_sink,
                                                        self.state.settings.allow_overlap,
                                                        self.state.settings.queue_sounds,
                                                    );
                                                    ctx.request_repaint();
                                                }
                                            }
                                        },
                                    );
                                });
                                resp
                            })
                            .inner;

                        let mut menu_modified = false;

                        bg_resp.context_menu(|ui| self.render_sound_context_menu(ui, sound, &mut menu_modified));
                        play_resp.context_menu(|ui| self.render_sound_context_menu(ui, sound, &mut menu_modified));
                        info_resp.context_menu(|ui| self.render_sound_context_menu(ui, sound, &mut menu_modified));
                        channels_resp.context_menu(|ui| self.render_sound_context_menu(ui, sound, &mut menu_modified));

                        if menu_modified {
                            sound_changed = true;
                        }

                        let ctrl = ctx.input(|i| i.modifiers.command || i.modifiers.ctrl);
                        let shift = ctx.input(|i| i.modifiers.shift);

                        let any_click = bg_resp.clicked()
                            || info_resp.clicked()
                            || channels_resp.clicked()
                            || (play_resp.clicked() && (ctrl || shift));

                        if any_click {
                            if shift {
                                if let Some(anchor) = self.last_selected_sound {
                                    let anchor_pos =
                                        all_ids.iter().position(|id| *id == anchor);
                                    let this_pos =
                                        all_ids.iter().position(|id| *id == sound.id);
                                    if let (Some(a), Some(b)) = (anchor_pos, this_pos) {
                                        let (lo, hi) =
                                            if a <= b { (a, b) } else { (b, a) };
                                        for id in &all_ids[lo..=hi] {
                                            self.selected_sounds.insert(*id);
                                        }
                                    }
                                } else {
                                    self.selected_sounds.clear();
                                    self.selected_sounds.insert(sound.id);
                                    self.last_selected_sound = Some(sound.id);
                                }
                            } else if ctrl {
                                if !self.selected_sounds.remove(&sound.id) {
                                    self.selected_sounds.insert(sound.id);
                                }
                                self.last_selected_sound = Some(sound.id);
                            } else {
                                self.selected_sounds.clear();
                                self.selected_sounds.insert(sound.id);
                                self.last_selected_sound = Some(sound.id);
                            }
                        }
                    });
                });
        });
        sound_changed
    }

    fn truncate_name(name: &str, max_chars: usize) -> String {
        let count = name.chars().count();
        if count <= max_chars {
            name.to_string()
        } else {
            let mut truncated = name
                .chars()
                .take(max_chars.saturating_sub(3))
                .collect::<String>();
            truncated.push_str("...");
            truncated
        }
    }
}

fn parse_cmd_string(cmd: &str) -> Vec<String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_quotes = false;

    for c in cmd.chars() {
        match c {
            '"' => in_quotes = !in_quotes,
            ' ' if !in_quotes => {
                if !current.is_empty() {
                    args.push(std::mem::take(&mut current));
                }
            }
            _ => current.push(c),
        }
    }
    if !current.is_empty() {
        args.push(current);
    }
    args
}

impl eframe::App for SoundboardApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if self.keybind_capture.is_some() {
            ctx.input_mut(|i| {
                i.events.retain(|e| !matches!(e, egui::Event::Key { .. }));
            });
            ctx.request_repaint_after(Duration::from_millis(30));
        }

        let mut incoming: Vec<String> = Vec::new();
        if let Some(rx) = &self.hotkey_rx {
            while let Ok(crate::GlobalEvent::HotkeyTriggered(key_str)) = rx.try_recv() {
                incoming.push(key_str);
            }
        }

        for key_str in incoming {
            if let Some(cap) = self.keybind_capture.take() {
                let key_only = key_str.rsplit('+').next().unwrap_or("");
                if key_only != "Escape" {
                    self.set_hotkey(cap.target, Some(key_str));
                }
                break;
            }

            if let Some(action) = ProgramHotkey::ALL.into_iter().find(|action| {
                action.binding(&self.state.settings).as_deref() == Some(key_str.as_str())
            }) {
                self.handle_program_hotkey(action);
                continue;
            }

            let sound_to_play = self
                .state
                .sounds
                .values()
                .find(|s| s.hotkey.as_deref() == Some(key_str.as_str()))
                .cloned();

            if let Some(sound) = sound_to_play {
                let (v_local, v_mic) = self.get_effective_volume(&sound);
                self.audio.play_sound(
                    sound.id,
                    &sound.name,
                    &sound.path,
                    v_local,
                    v_mic,
                    sound.headphones_enabled,
                    sound.mic_enabled,
                    &self.state.settings.default_output,
                    &self.state.settings.mic_sink,
                    self.state.settings.allow_overlap,
                    self.state.settings.queue_sounds,
                );
            }
        }

        self.render_ui(ctx);
        let is_playing = self.audio.has_active_sounds();
        if is_playing || self.active_download_id.is_some() {
            ctx.request_repaint_after(Duration::from_millis(50));
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.shutdown();
    }
}
