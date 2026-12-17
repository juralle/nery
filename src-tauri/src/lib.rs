use std::sync::Mutex;
use tauri::State;

pub struct AppState {
    pub screen: Mutex<bool>,
    pub audio: Mutex<bool>,
}

// Commands for the invocations in App.tsx
#[tauri::command]
fn is_capturing(state: State<AppState>) -> bool {
    *state.screen.lock().unwrap()
}

#[tauri::command]
fn toggle_capture(start: bool, state: State<AppState>) -> Result<(), String> {
    *state.screen.lock().unwrap() = start;
    Ok(())
}

#[tauri::command]
fn is_audio_capturing(state: State<AppState>) -> bool {
    *state.audio.lock().unwrap()
}

#[tauri::command]
fn toggle_audio_capture(start: bool, state: State<AppState>) -> Result<(), String> {
    *state.audio.lock().unwrap() = start;
    Ok(())
}

#[tauri::command]
fn search_all(_query: String) -> Vec<serde_json::Value> {
    // Backend search implementation
    vec![]
}

#[tauri::command]
fn search_screenshots(_query: String) -> Vec<serde_json::Value> {
    vec![]
}

#[tauri::command]
fn get_tray_state(state: State<AppState>) -> serde_json::Value {
    serde_json::json!({
        "screen": *state.screen.lock().unwrap(),
        "audio": *state.audio.lock().unwrap(),
        "paused": false,
        "reason": null
    })
}

#[tauri::command]
fn get_float_enabled() -> bool {
    true
}

#[tauri::command]
fn set_float_enabled(_enabled: bool) -> Result<(), String> {
    Ok(())
}

#[tauri::command]
fn get_auto_describe() -> bool {
    false
}

#[tauri::command]
fn set_auto_describe(_enabled: bool) -> Result<(), String> {
    Ok(())
}

#[tauri::command]
fn get_retention_days() -> u32 {
    30
}

#[tauri::command]
fn set_retention_days(_days: u32) -> Result<(), String> {
    Ok(())
}

#[tauri::command]
fn get_storage_stats() -> serde_json::Value {
    serde_json::json!({
        "total_images": 0,
        "total_bytes": 0,
        "oldest": null,
        "newest": null
    })
}

#[tauri::command]
fn get_audio_settings() -> serde_json::Value {
    serde_json::json!({
        "source": "mic",
        "save": false,
        "model": "balanced",
        "language": "auto"
    })
}

#[tauri::command]
fn set_audio_settings(
    _source: String,
    _save: bool,
    _model: String,
    _language: String,
) -> Result<(), String> {
    Ok(())
}

#[tauri::command]
fn get_privacy_status() -> serde_json::Value {
    serde_json::json!({ "paused": false, "reason": null })
}

#[tauri::command]
fn monitor_count() -> u32 {
    1
}

#[tauri::command]
fn get_capture_monitors() -> Vec<u32> {
    vec![0]
}

#[tauri::command]
fn set_capture_monitors(_indices: Vec<u32>) -> Result<(), String> {
    Ok(())
}

#[tauri::command]
fn get_privacy_apps() -> Vec<String> {
    vec![]
}

#[tauri::command]
fn set_privacy_apps(_apps: Vec<String>) -> Result<(), String> {
    Ok(())
}

#[tauri::command]
fn list_models() -> Vec<String> {
    vec![]
}

#[tauri::command]
fn open_main_window() -> Result<(), String> {
    Ok(())
}

#[tauri::command]
fn quit_app() -> Result<(), String> {
    Ok(())
}

#[tauri::command]
fn float_start_drag() -> Result<(), String> {
    Ok(())
}

#[tauri::command]
fn float_set_collapsed(_collapsed: bool) -> Result<(), String> {
    Ok(())
}

#[tauri::command]
fn set_capture_paused(_paused: bool) -> Result<(), String> {
    Ok(())
}

#[tauri::command]
fn stop_all_capture() -> Result<(), String> {
    Ok(())
}

#[tauri::command]
fn count_empty() -> u32 {
    0
}

#[tauri::command]
fn delete_screenshot(_id: i64) -> bool {
    false
}

#[tauri::command]
fn update_screenshot_text(_id: i64, _text: String) -> Result<(), String> {
    Ok(())
}

#[tauri::command]
fn get_screenshot_info(_id: i64) -> serde_json::Value {
    serde_json::json!({
        "id": _id,
        "text": "",
        "source": "none",
        "in_captures": false,
        "created_at": 0
    })
}

#[tauri::command]
fn export_screenshot(_id: i64, _dest: String) -> Result<(), String> {
    Ok(())
}

#[tauri::command]
fn purge_captures(_days: u32) -> u32 {
    0
}

#[tauri::command]
fn scan_folder(_folder_path: String) -> Vec<serde_json::Value> {
    vec![]
}

#[tauri::command]
fn natural_search(_query: String) -> serde_json::Value {
    serde_json::json!({ "topic": "", "shots": [] })
}

#[tauri::command]
fn lazy_ai_search(_query: String, _existing_ids: Vec<i64>, _search_id: u32) -> Result<(), String> {
    Ok(())
}

#[tauri::command]
fn cancel_ai_search() -> Result<(), String> {
    Ok(())
}

#[tauri::command]
fn deep_index_empty() -> Result<(), String> {
    Ok(())
}

#[tauri::command]
fn cancel_deep_index() -> Result<(), String> {
    Ok(())
}

#[tauri::command]
fn update_transcript(_id: i64, _text: String) -> Result<(), String> {
    Ok(())
}

#[tauri::command]
fn delete_transcript(_id: i64) -> Result<(), String> {
    Ok(())
}

#[tauri::command]
fn export_audio_clip(_id: i64, _dest: String) -> Result<(), String> {
    Ok(())
}

#[tauri::command]
fn export_transcript(_id: i64, _dest: String) -> Result<(), String> {
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState {
            screen: Mutex::new(false),
            audio: Mutex::new(false),
        })
        .invoke_handler(tauri::generate_handler![
            is_capturing,
            toggle_capture,
            is_audio_capturing,
            toggle_audio_capture,
            search_all,
            search_screenshots,
            get_tray_state,
            get_float_enabled,
            set_float_enabled,
            get_auto_describe,
            set_auto_describe,
            get_retention_days,
            set_retention_days,
            get_storage_stats,
            get_audio_settings,
            set_audio_settings,
            get_privacy_status,
            monitor_count,
            get_capture_monitors,
            set_capture_monitors,
            get_privacy_apps,
            set_privacy_apps,
            list_models,
            open_main_window,
            quit_app,
            float_start_drag,
            float_set_collapsed,
            set_capture_paused,
            stop_all_capture,
            count_empty,
            delete_screenshot,
            update_screenshot_text,
            get_screenshot_info,
            export_screenshot,
            purge_captures,
            scan_folder,
            natural_search,
            lazy_ai_search,
            cancel_ai_search,
            deep_index_empty,
            cancel_deep_index,
            update_transcript,
            delete_transcript,
            export_audio_clip,
            export_transcript
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
