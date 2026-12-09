use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct AppConfig {
    pub wows_replays_dir: Option<PathBuf>,
    pub paused: bool,
    pub linked_nickname: Option<String>,
    pub linked_clan: Option<String>,
}

fn config_path() -> Option<PathBuf> {
    ProjectDirs::from("dev", "pages.inkpads", "InkPadsDesktop")
        .map(|dirs| dirs.config_dir().join("config.json"))
}

pub fn load_config() -> AppConfig {
    let Some(path) = config_path() else {
        return AppConfig::default();
    };
    let Ok(raw) = fs::read_to_string(path) else {
        return AppConfig::default();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

pub fn save_config(cfg: &AppConfig) -> Result<(), String> {
    let path = config_path().ok_or_else(|| "Unable to resolve config directory".to_string())?;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("Failed to create config dir: {e}"))?;
    }
    let json = serde_json::to_string_pretty(cfg)
        .map_err(|e| format!("Failed to serialize config: {e}"))?;
    fs::write(&path, json).map_err(|e| format!("Failed to write config: {e}"))?;
    Ok(())
}

/// Normalizes a user-selected WoWS root or replays folder into the `replays` directory.
pub fn normalize_replays_dir(selected: &Path) -> Option<PathBuf> {
    if !selected.exists() || !selected.is_dir() {
        return None;
    }
    let name = selected
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if name == "replays" {
        return Some(selected.to_path_buf());
    }
    let nested = selected.join("replays");
    if nested.exists() && nested.is_dir() {
        return Some(nested);
    }
    None
}

/// Parses Steam's `libraryfolders.vdf` content for `"path"` entries.
pub fn parse_steam_library_paths(vdf_content: &str) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for line in vdf_content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("\"path\"") {
            let quoted = rest.trim();
            if quoted.starts_with('"') && quoted.ends_with('"') && quoted.len() >= 2 {
                let raw = &quoted[1..quoted.len() - 1];
                let unescaped = raw.replace("\\\\", "\\");
                if !unescaped.is_empty() {
                    paths.push(PathBuf::from(unescaped));
                }
            }
        }
    }
    paths
}

fn scan_wows_subdirs(parent: &Path, candidates: &mut Vec<PathBuf>) {
    if let Ok(entries) = fs::read_dir(parent) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                let fname = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                if fname.contains("world_of_warships") || fname.contains("world of warships") {
                    candidates.push(path.join("replays"));
                }
            }
        }
    }
}

/// Probes common World of Warships installation roots across Windows drives for a `replays` directory.
pub fn detect_replays_dir() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    let mut seen = HashSet::new();
    let mut push_unique = |p: PathBuf| {
        if seen.insert(p.clone()) {
            candidates.push(p);
        }
    };

    for letter in b'C'..=b'Z' {
        let drive = format!("{}:\\", letter as char);
        let drive_path = Path::new(&drive);
        if !drive_path.exists() {
            continue;
        }

        for rel in [
            r"Games\World_of_Warships\replays",
            r"Games\World_of_Warships_NA\replays",
            r"Games\World_of_Warships_EU\replays",
            r"Games\World_of_Warships_ASIA\replays",
            r"World_of_Warships\replays",
            r"Program Files\World_of_Warships\replays",
            r"Program Files (x86)\World_of_Warships\replays",
            r"Program Files (x86)\Steam\steamapps\common\World of Warships\replays",
            r"Program Files\Steam\steamapps\common\World of Warships\replays",
            r"SteamLibrary\steamapps\common\World of Warships\replays",
            r"Steam\steamapps\common\World of Warships\replays",
            r"Program Files\Epic Games\WorldOfWarships\replays",
            r"Program Files (x86)\Epic Games\WorldOfWarships\replays",
        ] {
            push_unique(drive_path.join(rel));
        }

        // Scan <Drive>:\Games and <Drive>:\ for any World_of_Warships* directory
        let mut discovered = Vec::new();
        scan_wows_subdirs(&drive_path.join("Games"), &mut discovered);
        scan_wows_subdirs(drive_path, &mut discovered);
        for p in discovered {
            push_unique(p);
        }
    }

    // Parse Steam libraryfolders.vdf for custom library drives
    for vdf_path in [
        PathBuf::from(r"C:\Program Files (x86)\Steam\steamapps\libraryfolders.vdf"),
        PathBuf::from(r"C:\Program Files\Steam\steamapps\libraryfolders.vdf"),
    ] {
        if let Ok(content) = fs::read_to_string(&vdf_path) {
            for lib in parse_steam_library_paths(&content) {
                push_unique(lib.join(r"steamapps\common\World of Warships\replays"));
            }
        }
    }

    candidates.into_iter().find(|p| p.exists() && p.is_dir())
}

pub fn resolve_replays_dir(cfg: &AppConfig) -> Option<PathBuf> {
    if let Some(saved) = &cfg.wows_replays_dir {
        if let Some(norm) = normalize_replays_dir(saved) {
            return Some(norm);
        }
    }
    detect_replays_dir()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_steam_library_vdf_paths() {
        let sample = r#"
        "libraryfolders"
        {
            "0"
            {
                "path"		"C:\\Program Files (x86)\\Steam"
            }
            "1"
            {
                "path"		"F:\\Games\\SteamLibrary"
            }
        }
        "#;
        let paths = parse_steam_library_paths(sample);
        assert_eq!(
            paths,
            vec![
                PathBuf::from(r"C:\Program Files (x86)\Steam"),
                PathBuf::from(r"F:\Games\SteamLibrary"),
            ]
        );
    }
}
