use actix_web::{web, HttpResponse};
use std::collections::HashMap;
use std::path::Path;

use crate::error::AppError;

#[derive(serde::Deserialize)]
pub struct CheckUpdatesRequest {
    pub version: Option<String>,
}

/// POST /api/util/check-updates
async fn check_updates(
    body: web::Json<CheckUpdatesRequest>,
) -> Result<HttpResponse, AppError> {
    let client_version = body
        .version
        .as_deref()
        .filter(|v| !v.is_empty())
        .ok_or_else(|| {
            AppError::BadRequest("No version supplied in request body".to_string())
        })?;

    let version_file = "/home/useradmin/api/mainapi/src/content/Highway63/Highway63.version";

    let disk_version = tokio::fs::read_to_string(version_file)
        .await
        .map_err(|e| AppError::Internal(format!("Failed to read version file: {}", e)))?;
    let disk_version = disk_version.trim();

    if client_version == disk_version {
        Ok(HttpResponse::Ok().body("Latest version installed"))
    } else {
        Ok(HttpResponse::Ok().json(serde_json::json!({
            "update": "available",
            "url": "https://bakosmp.go.ro/content/Highway63.exe"
        })))
    }
}

/// GET /api/util/games
async fn get_games() -> Result<HttpResponse, AppError> {
    let data_folder = "/home/useradmin/api/mainapi/src/data/";

    let mut entries = tokio::fs::read_dir(data_folder)
        .await
        .map_err(|e| AppError::Internal(format!("Unable to read data folder: {}", e)))?;

    // Group files by name (stem before extension)
    let mut game_files: HashMap<String, HashMap<String, String>> = HashMap::new();

    while let Ok(Some(entry)) = entries.next_entry().await {
        if let Some(filename) = entry.file_name().to_str() {
            let path = Path::new(filename);
            if let (Some(stem), Some(ext)) = (path.file_stem(), path.extension()) {
                let stem = stem.to_string_lossy().to_string();
                let ext = ext.to_string_lossy().to_string();
                game_files
                    .entry(stem)
                    .or_default()
                    .insert(ext.clone(), filename.to_string());
            }
        }
    }

    let mut games = Vec::new();

    for (name, file_types) in &game_files {
        let title = if let Some(title_file) = file_types.get("title") {
            tokio::fs::read_to_string(format!("{}{}", data_folder, title_file))
                .await
                .unwrap_or_default()
                .replace('\n', "")
        } else {
            continue;
        };

        let description = if let Some(desc_file) = file_types.get("description") {
            tokio::fs::read_to_string(format!("{}{}", data_folder, desc_file))
                .await
                .unwrap_or_default()
                .replace('\n', "")
        } else {
            String::new()
        };

        let image = file_types
            .get("jpg")
            .map(|f| format!("https://bakosmp.go.ro/data/{}", f))
            .unwrap_or_default();

        let file = file_types
            .get("exe")
            .map(|f| format!("https://bakosmp.go.ro/data/{}", f))
            .unwrap_or_default();

        games.push(serde_json::json!({
            name: {
                "title": title,
                "description": description,
                "image": image,
                "file": file
            }
        }));
    }

    Ok(HttpResponse::Ok().json(games))
}

pub fn configure_util(cfg: &mut web::ServiceConfig) {
    cfg.service(
        web::scope("/util")
            .route("/check-updates", web::post().to(check_updates))
            .route("/games", web::get().to(get_games)),
    );
}
