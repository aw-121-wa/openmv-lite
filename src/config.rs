use crate::workspace::Board;
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const DEFAULT_HTTP_PORT: u16 = 18080;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub last_port: String,
    pub last_script: Option<PathBuf>,
    pub watch_auto_push: bool,
    pub auto_reconnect: bool,
    pub auto_connect_on_start: bool,
    pub show_editor: bool,
    pub dataset_interval_ms: u64,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            last_port: String::new(),
            last_script: None,
            watch_auto_push: false,
            auto_reconnect: true,
            auto_connect_on_start: true,
            show_editor: true,
            dataset_interval_ms: 300,
        }
    }
}

pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn config_path(http_port: u16) -> PathBuf {
    let name = if http_port == DEFAULT_HTTP_PORT {
        "visionlink.json".to_owned()
    } else {
        format!("visionlink-{http_port}.json")
    };
    exe_dir().join(name)
}

impl AppConfig {
    pub fn load(http_port: u16) -> Self {
        let path = config_path(http_port);
        std::fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self, http_port: u16) {
        let path = config_path(http_port);
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, json);
        }
    }
}

#[derive(Clone, Debug)]
pub struct CliOptions {
    pub http_port: u16,
    pub board: Board,
    pub mcp_stdio: bool,
}

impl CliOptions {
    pub fn parse() -> Self {
        let mut board = std::env::current_exe()
            .ok()
            .and_then(|p| {
                let stem = p.file_stem()?.to_str()?;
                Board::parse(stem.rsplit('-').next()?)
            })
            .unwrap_or_default();
        let mut http_port = 0;
        let mut mcp_stdio = false;
        let args: Vec<String> = std::env::args().skip(1).collect();
        let mut i = 0;
        while i < args.len() {
            match args[i].as_str() {
                "--http-port" | "--port" | "-p" => {
                    if let Some(val) = args.get(i + 1).and_then(|s| s.parse::<u16>().ok()) {
                        if val >= 1024 {
                            http_port = val;
                        }
                        i += 1;
                    }
                }
                "--device" => {
                    if let Some(b) = args.get(i + 1).and_then(|v| Board::parse(v)) {
                        board = b;
                        i += 1;
                    }
                }
                "--mcp" => {
                    mcp_stdio = true;
                }
                arg if arg.starts_with("--http-port=") => {
                    if let Ok(val) = arg["--http-port=".len()..].parse::<u16>() {
                        if val >= 1024 {
                            http_port = val;
                        }
                    }
                }
                _ => {}
            }
            i += 1;
        }
        Self {
            board,
            http_port: if http_port == 0 {
                board.port()
            } else {
                http_port
            },
            mcp_stdio,
        }
    }
}
