//! Mobile entry point for Neuro Desktop (iOS/Android).

#[tauri::mobile_entry_point]
fn main() {
    neuro_desktop::run();
}
