use crate::config::exe_dir;
use crate::state::{AppShared, WorkerCommand};
use eframe::egui;
use std::io::{BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[cfg(windows)]
const CURL: &str = "curl.exe";
#[cfg(not(windows))]
const CURL: &str = "curl";
#[cfg(windows)]
const DFU_UTIL_WIN64_URL: &str = "https://github.com/arduino/dfu-util/releases/download/v0.11-arduino6/dfu-util-0.11-arduino6-windows_amd64.tar.gz";
const OPENMV_RELEASES_API: &str = "https://api.github.com/repos/openmv/openmv/releases?per_page=10";

/// Locate `dfu-util.exe` next to `openmv-lite.exe` first, then fall back to `PATH`.
pub fn find_dfu_util() -> Option<PathBuf> {
    #[cfg(windows)]
    let dir = exe_dir();
    #[cfg(windows)]
    let local_candidates = [
        dir.join("dfu-util.exe"),
        dir.join("dfu-util").join("dfu-util.exe"),
        dir.join("tools").join("dfu-util.exe"),
    ];
    #[cfg(windows)]
    for c in local_candidates {
        if c.is_file() {
            return Some(c);
        }
    }

    // Check PATH via `dfu-util --version`
    let mut cmd = Command::new("dfu-util");
    cmd.arg("--version")
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(windows)]
    cmd.creation_flags(CREATE_NO_WINDOW);
    if cmd.status().map(|s| s.success()).unwrap_or(false) {
        return Some(PathBuf::from("dfu-util"));
    }

    None
}

/// Parse `dfu-util -l` output and return the first OpenMV / STM32 DFU device VID:PID
/// (e.g. `37c5:924a` or `0483:df11`).
pub fn parse_openmv_dfu_id(list_output: &str) -> Option<String> {
    for line in list_output.lines() {
        if !line.contains("Found DFU:") {
            continue;
        }
        let Some(lb) = line.find('[') else { continue };
        let Some(rb) = line[lb + 1..].find(']') else {
            continue;
        };
        let vid_pid = line[lb + 1..lb + 1 + rb].trim().to_ascii_lowercase();
        if vid_pid.starts_with("37c5:")
            || vid_pid.starts_with("1209:")
            || vid_pid == "0483:df11"
        {
            return Some(vid_pid);
        }
    }
    None
}

fn log_msg(shared: &AppShared, egui_ctx: Option<&egui::Context>, msg: impl Into<String>) {
    if let Ok(mut st) = shared.write() {
        st.push_system_log(msg.into());
    }
    if let Some(ctx) = egui_ctx {
        ctx.request_repaint();
    }
}

#[cfg(not(windows))]
pub fn ensure_dfu_util(_: &AppShared, _: Option<&egui::Context>) -> Result<PathBuf, String> {
    find_dfu_util().ok_or_else(|| "请安装 dfu-util 并加入 PATH".to_owned())
}

#[cfg(windows)]
/// Ensure `dfu-util.exe` is available; if missing, automatically download the official
/// Arduino `dfu-util` 0.11 static Windows binary (173 KB) next to `openmv-lite.exe`.
pub fn ensure_dfu_util(shared: &AppShared, egui_ctx: Option<&egui::Context>) -> Result<PathBuf, String> {
    if let Some(existing) = find_dfu_util() {
        return Ok(existing);
    }

    log_msg(
        shared,
        egui_ctx,
        "[固件更新] 本机未检测到 dfu-util.exe，正在自动下载官方 dfu-util (约 173 KB)...",
    );

    let dir = exe_dir();
    let tmp_tar = dir.join("dfu-util-tmp.tar.gz");
    let extract_dir = dir.join("dfu-util-extract-tmp");
    let _ = std::fs::remove_dir_all(&extract_dir);
    let _ = std::fs::create_dir_all(&extract_dir);

    let mut dl = Command::new(CURL);
    dl.args(["-sSL", "--fail", "--max-time", "45", DFU_UTIL_WIN64_URL, "-o"])
        .arg(&tmp_tar);
    #[cfg(windows)]
    dl.creation_flags(CREATE_NO_WINDOW);

    let dl_ok = dl.status().map(|s| s.success()).unwrap_or(false);
    if !dl_ok || !tmp_tar.is_file() {
        let _ = std::fs::remove_file(&tmp_tar);
        let _ = std::fs::remove_dir_all(&extract_dir);
        return Err("自动下载 dfu-util.exe 失败（请检查网络连接，或手动将 dfu-util.exe 放到程序同目录）".to_owned());
    }

    let mut untar = Command::new("tar.exe");
    untar.arg("-xzf").arg(&tmp_tar).arg("-C").arg(&extract_dir);
    #[cfg(windows)]
    untar.creation_flags(CREATE_NO_WINDOW);

    let untar_ok = untar.status().map(|s| s.success()).unwrap_or(false);
    let _ = std::fs::remove_file(&tmp_tar);

    let src_exe = extract_dir.join("windows_amd64").join("dfu-util.exe");
    let dst_exe = dir.join("dfu-util.exe");
    if !untar_ok || !src_exe.is_file() {
        let _ = std::fs::remove_dir_all(&extract_dir);
        return Err("解压 dfu-util.exe 失败".to_owned());
    }

    std::fs::copy(&src_exe, &dst_exe)
        .map_err(|e| format!("保存 dfu-util.exe 失败: {e}"))?;
    let _ = std::fs::remove_dir_all(&extract_dir);

    log_msg(
        shared,
        egui_ctx,
        format!("[固件更新] dfu-util.exe 已自动准备就绪 -> {}", dst_exe.display()),
    );
    Ok(dst_exe)
}

/// Download & extract the official OpenMV firmware `.dfu` for `board` (e.g. `OPENMV4P`)
/// from GitHub Releases (`channel`: `"stable"` or `"development"`), with local caching.
fn fetch_official_firmware_dfu(
    board: &str,
    channel: &str,
    shared: &AppShared,
    egui_ctx: Option<&egui::Context>,
) -> Result<(String, PathBuf), String> {
    let board_upper = board.trim().to_ascii_uppercase();
    let use_dev = channel.eq_ignore_ascii_case("development") || channel.eq_ignore_ascii_case("dev");

    log_msg(
        shared,
        egui_ctx,
        format!(
            "[固件更新] 正在查询 GitHub 官方 OpenMV 最新{}固件 ({board_upper})...",
            if use_dev { "开发版" } else { "稳定版" }
        ),
    );

    let mut api = Command::new(CURL);
    api.args([
        "-sSL",
        "--fail",
        "--max-time",
        "20",
        "-H",
        "User-Agent: openmv-lite",
        OPENMV_RELEASES_API,
    ]);
    #[cfg(windows)]
    api.creation_flags(CREATE_NO_WINDOW);
    let out = api
        .output()
        .map_err(|e| format!("调用 curl 查询 GitHub API 失败: {e}"))?;
    if !out.status.success() {
        return Err("查询 GitHub Releases 失败（请检查网络连接）".to_owned());
    }

    let releases: serde_json::Value = serde_json::from_slice(&out.stdout)
        .map_err(|e| format!("解析 GitHub Releases JSON 失败: {e}"))?;
    let arr = releases
        .as_array()
        .ok_or_else(|| "GitHub Releases 响应格式异常".to_owned())?;

    let target_rel = if use_dev {
        arr.iter()
            .find(|r| r.get("tag_name").and_then(|t| t.as_str()) == Some("development"))
    } else {
        arr.iter().find(|r| {
            let prerelease = r.get("prerelease").and_then(|b| b.as_bool()).unwrap_or(false);
            let tag = r.get("tag_name").and_then(|t| t.as_str()).unwrap_or("");
            !prerelease && tag.starts_with('v')
        })
    }
    .ok_or_else(|| "未找到匹配的 OpenMV 官方 Release".to_owned())?;

    let tag = target_rel
        .get("tag_name")
        .and_then(|t| t.as_str())
        .unwrap_or("latest")
        .to_owned();
    let assets = target_rel
        .get("assets")
        .and_then(|a| a.as_array())
        .ok_or_else(|| "Release 不包含任何固件资产".to_owned())?;

    // Prefer per-board zip (`firmware_OPENMV4P.zip`), fallback to combined `firmware_vX.Y.Z.zip`
    let per_board_name = format!("firmware_{board_upper}.zip");
    let chosen_asset = assets
        .iter()
        .find(|a| a.get("name").and_then(|n| n.as_str()) == Some(per_board_name.as_str()))
        .or_else(|| {
            assets.iter().find(|a| {
                a.get("name")
                    .and_then(|n| n.as_str())
                    .map(|n| n.starts_with("firmware_") && n.ends_with(".zip"))
                    .unwrap_or(false)
            })
        })
        .ok_or_else(|| format!("Release {tag} 中未找到适配 {board_upper} 的固件包"))?;

    let asset_name = chosen_asset
        .get("name")
        .and_then(|n| n.as_str())
        .unwrap_or("firmware.zip");
    let download_url = chosen_asset
        .get("browser_download_url")
        .and_then(|u| u.as_str())
        .ok_or_else(|| "缺少固件下载地址".to_owned())?;
    let size_mb = chosen_asset
        .get("size")
        .and_then(|s| s.as_u64())
        .unwrap_or(0) as f64
        / (1024.0 * 1024.0);

    let cache_dir = exe_dir().join("firmware_cache").join(&tag);
    let _ = std::fs::create_dir_all(&cache_dir);
    let cached_dfu = cache_dir.join(format!("{board_upper}_openmv.dfu"));
    if cached_dfu.is_file() && !use_dev {
        log_msg(
            shared,
            egui_ctx,
            format!("[固件更新] 命中本地缓存固件 {tag} ({board_upper}) -> {}", cached_dfu.display()),
        );
        return Ok((tag, cached_dfu));
    }

    let zip_path = cache_dir.join(asset_name);
    log_msg(
        shared,
        egui_ctx,
        format!("[固件更新] 发现 {tag}，正在下载 {asset_name} ({size_mb:.1} MB)..."),
    );

    let mut dl = Command::new(CURL);
    dl.args(["-sSL", "--fail", "--max-time", "300", download_url, "-o"])
        .arg(&zip_path);
    #[cfg(windows)]
    dl.creation_flags(CREATE_NO_WINDOW);
    if !dl.status().map(|s| s.success()).unwrap_or(false) || !zip_path.is_file() {
        let _ = std::fs::remove_file(&zip_path);
        return Err(format!("下载固件包 {asset_name} 失败"));
    }

    log_msg(
        shared,
        egui_ctx,
        format!("[固件更新] 下载完成，正在解压 {board_upper} 固件 (.dfu)..."),
    );

    // Extract either `<BOARD>/openmv.dfu` (combined zip) or `openmv.dfu` (per-board zip)
    let extract_dir = cache_dir.join("extract_tmp");
    let _ = std::fs::remove_dir_all(&extract_dir);
    let _ = std::fs::create_dir_all(&extract_dir);

    let candidates = [
        format!("{board_upper}/openmv.dfu"),
        "openmv.dfu".to_owned(),
        format!("{board_upper}/firmware.bin"),
        "firmware.bin".to_owned(),
    ];

    let mut found_file: Option<PathBuf> = None;
    for member in &candidates {
        #[cfg(windows)]
        let mut ex = Command::new("tar.exe");
        #[cfg(target_os = "macos")]
        let mut ex = Command::new("tar");
        #[cfg(not(any(windows, target_os = "macos")))]
        let mut ex = Command::new("bsdtar");
        ex.arg("-xf")
            .arg(&zip_path)
            .arg("-C")
            .arg(&extract_dir)
            .arg(member);
        #[cfg(windows)]
        ex.creation_flags(CREATE_NO_WINDOW);
        let status = ex.status();
        #[cfg(not(any(windows, target_os = "macos")))]
        let status = status.or_else(|_| {
            Command::new("unzip")
                .arg("-o").arg(&zip_path).arg(member).arg("-d").arg(&extract_dir)
                .status()
        });
        if !status.map_err(|e| format!("无法启动 ZIP 解压工具: {e}"))?.success() {
            continue;
        }
        let candidate_path = extract_dir.join(member);
        if candidate_path.is_file() {
            found_file = Some(candidate_path);
            break;
        }
    }

    let Some(extracted) = found_file else {
        let _ = std::fs::remove_dir_all(&extract_dir);
        return Err(format!("固件包 {asset_name} 中未找到 {board_upper}/openmv.dfu"));
    };

    let target_ext = extracted
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("dfu");
    let final_path = cache_dir.join(format!("{board_upper}_openmv.{target_ext}"));
    std::fs::copy(&extracted, &final_path)
        .map_err(|e| format!("复制解压后的固件失败: {e}"))?;
    let _ = std::fs::remove_dir_all(&extract_dir);
    let _ = std::fs::remove_file(&zip_path);

    log_msg(
        shared,
        egui_ctx,
        format!("[固件更新] 官方固件 {tag} ({board_upper}) 已就绪！"),
    );
    Ok((tag, final_path))
}

/// One-click online firmware upgrade: downloads `dfu-util.exe` (if missing) + latest official
/// OpenMV firmware from GitHub Releases, software-jumps into DFU, flashes, and auto-reconnects.
pub fn spawn_online_firmware_update(
    board: String,
    channel: String,
    shared: AppShared,
    cmd_tx: Sender<WorkerCommand>,
    egui_ctx: Option<egui::Context>,
) -> Result<(), String> {
    {
        let mut st = shared
            .write()
            .map_err(|_| "state lock poisoned".to_owned())?;
        if st.dfu_busy {
            return Err("已有固件更新任务正在进行中，请等待完成".to_owned());
        }
        st.dfu_busy = true;
    }

    std::thread::Builder::new()
        .name("dfu-online-updater".to_owned())
        .spawn(move || {
            match fetch_official_firmware_dfu(&board, &channel, &shared, egui_ctx.as_ref()) {
                Ok((_tag, fw_path)) => {
                    let ext = fw_path
                        .extension()
                        .and_then(|e| e.to_str())
                        .unwrap_or("dfu")
                        .to_ascii_lowercase();
                    run_firmware_update_worker(
                        &fw_path,
                        &ext,
                        None,
                        &shared,
                        &cmd_tx,
                        egui_ctx.as_ref(),
                    );
                }
                Err(e) => {
                    log_msg(&shared, egui_ctx.as_ref(), format!("[固件更新] {e}"));
                }
            }
            if let Ok(mut st) = shared.write() {
                st.dfu_busy = false;
            }
            if let Some(ctx) = egui_ctx.as_ref() {
                ctx.request_repaint();
            }
        })
        .map_err(|e| format!("无法启动在线固件更新线程: {e}"))?;

    Ok(())
}

/// Spawn a non-blocking background thread to update OpenMV firmware without any physical jumper:
/// 1. Locate `dfu-util`
/// 2. If serial-connected, send `SYS_BOOT` (`0x11`) so OpenMV jumps straight into DFU mode
/// 3. Poll `dfu-util -l` for up to 8s to detect `37c5:*` or `0483:df11`
/// 4. Flash `.dfu` (or `.bin` with address) with `:leave` so the camera auto-reboots
/// 5. Existing auto-reconnect loop reconnects the upgraded firmware automatically
pub fn spawn_firmware_update(
    firmware_path: PathBuf,
    bin_address: Option<String>,
    shared: AppShared,
    cmd_tx: Sender<WorkerCommand>,
    egui_ctx: Option<egui::Context>,
) -> Result<(), String> {
    if !firmware_path.is_file() {
        return Err(format!("固件文件不存在: {}", firmware_path.display()));
    }

    let ext = firmware_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if ext != "dfu" && ext != "bin" {
        return Err("仅支持 .dfu（推荐，自带地址）或 .bin 固件文件".to_owned());
    }

    {
        let mut st = shared
            .write()
            .map_err(|_| "state lock poisoned".to_owned())?;
        if st.dfu_busy {
            return Err("已有固件更新任务正在进行中，请等待完成".to_owned());
        }
        st.dfu_busy = true;
    }

    std::thread::Builder::new()
        .name("dfu-updater".to_owned())
        .spawn(move || {
            run_firmware_update_worker(
                &firmware_path,
                &ext,
                bin_address.as_deref(),
                &shared,
                &cmd_tx,
                egui_ctx.as_ref(),
            );
            if let Ok(mut st) = shared.write() {
                st.dfu_busy = false;
            }
            if let Some(ctx) = egui_ctx.as_ref() {
                ctx.request_repaint();
            }
        })
        .map_err(|e| format!("无法启动固件更新线程: {e}"))?;

    Ok(())
}

fn run_firmware_update_worker(
    firmware_path: &Path,
    ext: &str,
    bin_address: Option<&str>,
    shared: &AppShared,
    cmd_tx: &Sender<WorkerCommand>,
    egui_ctx: Option<&egui::Context>,
) {
    let dfu_util = match ensure_dfu_util(shared, egui_ctx) {
        Ok(p) => p,
        Err(e) => {
            log_msg(shared, egui_ctx, format!("[固件更新] {e}"));
            return;
        }
    };

    log_msg(
        shared,
        egui_ctx,
        format!(
            "[固件更新] 准备刷写: {} (使用 {})",
            firmware_path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("firmware"),
            dfu_util.display()
        ),
    );

    // Step 1: Software-jump into DFU mode if currently connected via serial (zero jumper!)
    let was_connected = shared.read().map(|st| st.connected).unwrap_or(false);
    if was_connected {
        let _ = cmd_tx.send(WorkerCommand::EnterBootloader);
        std::thread::sleep(Duration::from_millis(600));
    }

    // Step 2: Poll `dfu-util -l` for up to 8 seconds for OpenMV / STM32 DFU device
    log_msg(
        shared,
        egui_ctx,
        "[固件更新] 正在等待 OpenMV DFU 设备就绪 (37C5:* / 0483:DF11)...",
    );

    let deadline = Instant::now() + Duration::from_secs(8);
    let mut detected_id: Option<String> = None;
    while Instant::now() < deadline {
        let mut list_cmd = Command::new(&dfu_util);
        list_cmd.arg("-l");
        #[cfg(windows)]
        list_cmd.creation_flags(CREATE_NO_WINDOW);
        if let Ok(out) = list_cmd.output() {
            let text = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            if let Some(id) = parse_openmv_dfu_id(&text) {
                detected_id = Some(id);
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(400));
    }

    let Some(vid_pid) = detected_id else {
        log_msg(
            shared,
            egui_ctx,
            "[固件更新] 超时未检测到 DFU 设备。若板子已变砖无法串口连接，请短接 BOOT 进 DFU 后再点[更新固件]。",
        );
        return;
    };

    log_msg(
        shared,
        egui_ctx,
        format!("[固件更新] 已发现 DFU 设备 [{vid_pid}]，开始写入 Flash（请勿拔线）..."),
    );

    // Step 3: Build dfu-util flash command
    let mut flash_cmd = Command::new(&dfu_util);
    flash_cmd.args(["-d", &vid_pid, "-a", "0", "-D"]);
    flash_cmd.arg(firmware_path);
    if ext == "bin" {
        let addr = bin_address.unwrap_or("0x08040000");
        flash_cmd.args(["-s", &format!("{addr}:leave")]);
    } else {
        flash_cmd.args(["-s", ":leave"]);
    }
    flash_cmd.stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(windows)]
    flash_cmd.creation_flags(CREATE_NO_WINDOW);

    let mut child = match flash_cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            log_msg(shared, egui_ctx, format!("[固件更新] 启动 dfu-util 失败: {e}"));
            return;
        }
    };

    // Stream stdout progress lines (handling `\r` progress bar updates cleanly)
    let stdout_handle = child.stdout.take().map(|out| {
        let sh = shared.clone();
        let ctx = egui_ctx.cloned();
        std::thread::spawn(move || stream_dfu_output(out, &sh, ctx.as_ref()))
    });
    let stderr_handle = child.stderr.take().map(|err| {
        let sh = shared.clone();
        let ctx = egui_ctx.cloned();
        std::thread::spawn(move || stream_dfu_output(err, &sh, ctx.as_ref()))
    });

    let status = child.wait();
    if let Some(h) = stdout_handle {
        let _ = h.join();
    }
    if let Some(h) = stderr_handle {
        let _ = h.join();
    }

    match status {
        Ok(s) if s.success() => {
            log_msg(
                shared,
                egui_ctx,
                "[固件更新] 刷写成功！设备正在自动重启，稍后将自动重连新固件。",
            );
        }
        Ok(s) => {
            log_msg(
                shared,
                egui_ctx,
                format!("[固件更新] 刷写结束但返回非零状态 ({s})，请检查上方日志。"),
            );
        }
        Err(e) => {
            log_msg(shared, egui_ctx, format!("[固件更新] 等待刷写进程异常: {e}"));
        }
    }
}

fn stream_dfu_output<R: Read>(reader: R, shared: &AppShared, egui_ctx: Option<&egui::Context>) {
    let mut br = BufReader::new(reader);
    let mut byte = [0u8; 1];
    let mut line = Vec::with_capacity(128);
    let mut last_pct_log = Instant::now() - Duration::from_secs(5);

    while br.read(&mut byte).unwrap_or(0) > 0 {
        let b = byte[0];
        if b == b'\n' || b == b'\r' {
            if !line.is_empty() {
                let text = String::from_utf8_lossy(&line).trim().to_owned();
                line.clear();
                if text.is_empty() {
                    continue;
                }
                // Throttle noisy `\r` progress bar ticks to ~1 per 400ms (always log 100% / non-bar lines)
                let is_progress = text.contains('[') && text.contains('%');
                if !is_progress
                    || text.contains("100%")
                    || last_pct_log.elapsed() >= Duration::from_millis(400)
                {
                    if is_progress {
                        last_pct_log = Instant::now();
                    }
                    log_msg(shared, egui_ctx, format!("[DFU] {text}"));
                }
            }
        } else if line.len() < 512 {
            line.push(b);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_openmv_dfu_id() {
        let sample = "\
dfu-util 0.11
Found DFU: [37c5:924a] ver=0200, devnum=12, cfg=1, intf=0, alt=0, name=\"@Internal Flash\"
Found DFU: [0483:df11] ver=0200, devnum=13, cfg=1, intf=0, alt=0, name=\"@Internal Flash\"
";
        assert_eq!(parse_openmv_dfu_id(sample).as_deref(), Some("37c5:924a"));
        assert_eq!(parse_openmv_dfu_id("Found DFU: [0483:df11] ver=0200").as_deref(), Some("0483:df11"));
        assert_eq!(parse_openmv_dfu_id("Found DFU: [cafe:babe] ver=0100"), None);
    }
}
