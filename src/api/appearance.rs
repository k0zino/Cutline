//! Tauri uses a new loopback port on each launch. Keep explicit visual
//! preferences in the app data directory, separate from per-project drafts.
use std::{fs, path::Path, sync::Arc};

use axum::{Json, extract::State, http::StatusCode};
use serde::{Deserialize, Serialize};

use super::App;

const FILE: &str = "appearance.json";

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Sidebar {
    Auto,
    Open,
    Closed,
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Theme {
    System,
    Light,
    Dark,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Appearance {
    sidebar: Sidebar,
    theme: Theme,
}

fn read(dir: &Path) -> Option<Appearance> {
    let path = dir.join(FILE);
    let info = fs::symlink_metadata(&path).ok()?;
    if !info.is_file() || info.len() > 1024 {
        return None;
    }
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn write(dir: &Path, prefs: &Appearance) -> anyhow::Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(dir)?;
    serde_json::to_writer(&mut temp, prefs)?;
    temp.persist(dir.join(FILE))?;
    Ok(())
}

pub(super) async fn load(State(app): State<Arc<App>>) -> Json<Option<Appearance>> {
    let saved = tokio::task::spawn_blocking(move || read(app.store.data_dir())).await;
    Json(saved.unwrap_or_default())
}

pub(super) async fn save(State(app): State<Arc<App>>, Json(prefs): Json<Appearance>) -> StatusCode {
    match tokio::task::spawn_blocking(move || write(app.store.data_dir(), &prefs)).await {
        Ok(Ok(())) => StatusCode::NO_CONTENT,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn only_explicit_visual_choices_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(read(root).is_none());
        for sidebar in ["closed", "open", "auto"] {
            let value = json!({"sidebar":sidebar, "theme":"light"});
            write(root, &serde_json::from_value(value.clone()).unwrap()).unwrap();
            assert_eq!(serde_json::to_value(read(root)).unwrap(), value);
        }
        for invalid in [
            json!({"sidebar":"drawer", "theme":"dark"}),
            json!({"sidebar":"open", "theme":"dark", "draft":"ignored"}),
        ] {
            assert!(serde_json::from_value::<Appearance>(invalid).is_err());
        }
        fs::write(root.join(FILE), b"{").unwrap();
        assert!(read(root).is_none());
    }
}
