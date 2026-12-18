//! Read-only camera sources. Only the GUI can open files or start a network connection.
use crate::state::{AppShared, FrameData, MAX_HISTORY_FRAMES};
use eframe::egui;
use std::{
    io::{Cursor, Read, Write},
    net::{SocketAddr, TcpStream},
    path::PathBuf,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver},
        Arc,
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const MAX_FILE: usize = 16 * 1024 * 1024;
const HISTORY_BYTES: usize = 192 * 1024 * 1024;
static SEQ: AtomicU64 = AtomicU64::new(1 << 40);

pub(crate) fn decode(data: Vec<u8>) -> Result<FrameData, String> {
    if data.len() > MAX_FILE {
        return Err("文件超过 16 MiB".into());
    }
    let reader = image::ImageReader::new(Cursor::new(&data))
        .with_guessed_format()
        .map_err(|e| e.to_string())?;
    let format = reader.format().ok_or("无法识别图片格式")?;
    let (w, h) = reader.into_dimensions().map_err(|e| e.to_string())?;
    if w == 0 || h == 0 || w > 4096 || h > 4096 || u64::from(w) * u64::from(h) > 8_847_360 {
        return Err("图片尺寸超限".into());
    }
    let rgb = image::load_from_memory_with_format(&data, format)
        .map_err(|e| e.to_string())?
        .into_rgb8()
        .into_raw();
    Ok(FrameData {
        width: w,
        height: h,
        rgb,
        jpeg: (format == image::ImageFormat::Jpeg).then_some(data),
        seq: SEQ.fetch_add(1, Ordering::Relaxed),
        ts_ms: SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64,
        log_cursor: 0,
    })
}

fn endpoint(url: &str) -> Result<(SocketAddr, String), String> {
    let url = url
        .trim()
        .strip_prefix("http://")
        .ok_or("仅支持 http://IP:端口/路径")?;
    let (host, path) = url.split_once('/').unwrap_or((url, ""));
    if !path.bytes().all(|b| b.is_ascii_graphic()) {
        return Err("路径包含非法字符".into());
    }
    let addr: SocketAddr = host.parse().map_err(|_| "请填写数字 IP 和端口")?;
    Ok((addr, format!("/{path}")))
}

fn stream(url: &str, mut emit: impl FnMut(FrameData) -> bool) -> Result<(), String> {
    let (addr, path) = endpoint(url)?;
    let timeout = Duration::from_secs(5);
    let mut sock = TcpStream::connect_timeout(&addr, timeout).map_err(|e| e.to_string())?;
    sock.set_read_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    sock.set_write_timeout(Some(timeout))
        .map_err(|e| e.to_string())?;
    write!(sock,"GET {path} HTTP/1.0\r\nHost: {addr}\r\nAccept: multipart/x-mixed-replace, image/jpeg\r\nConnection: close\r\n\r\n").map_err(|e|e.to_string())?;
    read_stream(sock, &mut emit)
}

fn read_stream(
    mut input: impl Read,
    emit: &mut impl FnMut(FrameData) -> bool,
) -> Result<(), String> {
    let mut buf = [0u8; 16384];
    let mut header = Vec::new();
    let mut body = false;
    let mut jpeg = vec![];
    let mut previous = 0;
    let mut skipped = 0;
    loop {
        let n = input.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("视频流已结束".into());
        }
        for &b in &buf[..n] {
            if !body {
                header.push(b);
                if header.len() > 16384 {
                    return Err("HTTP 响应头过长".into());
                }
                if header.ends_with(b"\r\n\r\n") || header.ends_with(b"\n\n") {
                    let text = String::from_utf8_lossy(&header).to_ascii_lowercase();
                    if text.split_whitespace().nth(1) != Some("200") {
                        return Err(format!(
                            "HTTP 请求失败: {}",
                            text.lines().next().unwrap_or("")
                        ));
                    }
                    if text.contains("text/html") {
                        return Err("收到网页，请检查视频路径（MaixCam 用 /stream）".into());
                    }
                    if text.contains("transfer-encoding: chunked") {
                        return Err("暂不支持 chunked 视频流".into());
                    }
                    body = true;
                }
                continue;
            }
            // Some camera servers omit per-part Content-Length. Keep markers across reads.
            if jpeg.is_empty() {
                skipped += 1;
                if skipped > 65536 {
                    return Err("未找到 JPEG 帧".into());
                }
                if previous == 255 && b == 216 {
                    jpeg.extend_from_slice(&[255, 216]);
                    skipped = 0;
                }
            } else {
                jpeg.push(b);
                if jpeg.len() > MAX_FILE {
                    return Err("单帧超过 16 MiB".into());
                }
                if previous == 255 && b == 217 {
                    let frame = decode(std::mem::take(&mut jpeg))?;
                    if !emit(frame) {
                        return Ok(());
                    }
                }
            }
            previous = b;
        }
    }
}

enum Source {
    Files(Vec<PathBuf>),
    Network(String),
}
type Message = Result<FrameData, String>;

#[derive(Default)]
pub struct Panel {
    pub open: bool,
    pub board:crate::workspace::Board,
    url: String,
    rx: Option<Receiver<Message>>,
    pub status: String,
    first: bool,
    files: bool,
    count: usize,
}

fn size(f: &FrameData) -> usize {
    f.rgb.len() + f.jpeg.as_ref().map_or(0, Vec::len)
}

pub(crate) fn publish(
    shared: &AppShared,
    mut frame: FrameData,
    first: bool,
    files: bool,
) -> Result<(), String> {
    let mut st = shared.write().map_err(|_| "状态不可用")?;
    if st.connected || st.dfu_busy {
        return Err("请先断开 USB 或等待升级完成".into());
    }
    if first {
        st.frame_history.clear();
        st.frame = None;
        st.prev_frame = None;
        st.anchor_frame = None;
    }
    let mut bytes = st.frame_history.iter().map(|f| size(f)).sum::<usize>() + size(&frame);
    while st.frame_history.len() >= MAX_HISTORY_FRAMES || bytes > HISTORY_BYTES {
        if files {
            return Err("达到 192 MiB 缓存上限，后续图片未导入".into());
        }
        if let Some(old) = st.frame_history.pop_front() {
            bytes -= size(&old)
        } else {
            return Err("图片过大".into());
        }
    }
    st.external_source = Some(if files { "images" } else { "mjpeg" });
    frame.log_cursor = st.total_logs_pushed;
    let f = Arc::new(frame);
    st.prev_frame = st.frame.replace(f.clone());
    st.frame_history.push_back(f);
    Ok(())
}

impl Panel {
    fn start(&mut self, source: Source, ctx: &egui::Context) {
        self.first = true;
        self.count = 0;
        self.files = matches!(source, Source::Files(_));
        let (tx, rx) = mpsc::sync_channel(2);
        self.rx = Some(rx);
        self.status = "正在读取…".into();
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let emit = |frame| {
                let ok = tx.send(Ok(frame)).is_ok();
                ctx.request_repaint();
                ok
            };
            let result = match source {
                Source::Network(url) => stream(&url, emit),
                Source::Files(paths) => paths.iter().try_for_each(|path| {
                    let mut bytes = vec![];
                    std::fs::File::open(path)
                        .and_then(|f| f.take(MAX_FILE as u64 + 1).read_to_end(&mut bytes))
                        .map_err(|e| e.to_string())?;
                    let frame = decode(bytes).map_err(|e| format!("{}: {e}", path.display()))?;
                    if emit(frame) {
                        Ok(())
                    } else {
                        Err("已停止".into())
                    }
                }),
            };
            if let Err(e) = result {
                let _ = tx.send(Err(e));
            }
            ctx.request_repaint();
        });
    }

    // Return true when the first valid frame replaces the previous source.
    pub fn tick(&mut self, ctx: &egui::Context, shared: &AppShared) -> bool {
        let blocked = shared
            .read()
            .map(|s| s.connected || s.dfu_busy || s.maix.host.is_some())
            .unwrap_or(true);
        let mut changed = false;
        if blocked && self.rx.take().is_some() {
            self.status = "设备已接管".into()
        }
        if let Some(rx) = &self.rx {
            ctx.request_repaint_after(Duration::from_millis(40));
            let result = match rx.try_recv() {
                Ok(Ok(f)) => publish(shared, f, self.first, self.files).map(|_| {
                    changed = self.first;
                    self.first = false;
                    self.count += 1;
                    self.status = format!(
                        "{} · {} 帧",
                        if self.files { "导入中" } else { "MJPEG" },
                        self.count
                    );
                }),
                Ok(Err(e)) => Err(e),
                Err(mpsc::TryRecvError::Empty) => Ok(()),
                Err(mpsc::TryRecvError::Disconnected) => {
                    Err(format!("已导入 {} 张 · 空格回放", self.count))
                }
            };
            if let Err(e) = result {
                self.status = e;
                self.rx = None;
            }
        }
        if self.open {
            let mut open = true;
            egui::Window::new(format!("{} · 图像源",self.board.name()))
                .open(&mut open)
                .resizable(false)
                .show(ctx, |ui| {
                    ui.label("只读图像输入 · 不控制板端脚本或固件");
                    if blocked {
                        ui.label("请先断开 OpenMV 或 MaixCam SSH。");
                    }
                    ui.add_enabled_ui(!blocked && self.rx.is_none(), |ui| {
                        if ui.button("批量导入 JPG / PNG").clicked() {
                            if let Some(mut paths) = rfd::FileDialog::new()
                                .add_filter("Images", &["jpg", "jpeg", "png"])
                                .pick_files()
                            {
                                paths.sort();
                                if paths.len() > MAX_HISTORY_FRAMES {
                                    self.status = "每批最多 240 张".into()
                                } else {
                                    self.start(Source::Files(paths), ctx)
                                }
                            }
                        }
                        ui.label("按文件名排序 · 最多 240 帧 / 192 MiB · 同批建议相同分辨率");
                        ui.separator();
                        let example=if self.board==crate::workspace::Board::K230 {"http://192.168.1.100:8080/"}else{"http://192.168.1.100:8000/stream"};
                        ui.label("局域网 MJPEG · 使用板端显示的 IP 和端口");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.url)
                                .desired_width(350.)
                                .hint_text(example),
                        );
                        if ui.button("连接 MJPEG").clicked() {
                            self.start(Source::Network(self.url.clone()), ctx);
                        }
                    });
                    if self.rx.is_some() && ui.button("停止读取 · 保留缓存").clicked() {
                        self.rx = None;
                        self.status = "已停止 · 仅显示缓存".into();
                    }
                    ui.label(&self.status);
                });
            self.open = open;
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    const HEAD: &[u8] =
        b"HTTP/1.1 200 OK\r\nContent-Type: multipart/x-mixed-replace; boundary=frame\r\n\r\n";
    fn jpg() -> Vec<u8> {
        crate::vision::encode_rgb_to_jpeg(&[200, 22, 33, 240, 10, 5], 2, 1, 90).unwrap()
    }

    #[test]
    fn local_camera_to_mcp_and_usb_handoff() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/stream", listener.local_addr().unwrap());
        let camera = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut req = BufReader::new(&socket);
            let mut line = String::new();
            req.read_line(&mut line).unwrap();
            assert_eq!(line, "GET /stream HTTP/1.0\r\n");
            loop {
                line.clear();
                if req.read_line(&mut line).unwrap() == 0 || line == "\r\n" {
                    break;
                }
            }
            socket.write_all(HEAD).unwrap();
            for _ in 0..2 {
                socket
                    .write_all(b"--frame\r\nContent-Type: image/jpeg\r\n\r\n")
                    .unwrap();
                socket.write_all(&jpg()).unwrap();
            }
        });
        let shared = AppShared::default();
        let mut count = 0;
        stream(&url, |frame| {
            publish(&shared, frame, count == 0, false).unwrap();
            count += 1;
            count < 2
        })
        .unwrap();
        camera.join().unwrap();
        let (tx, _) = mpsc::channel();
        let req = r#"{"jsonrpc":"2.0","id":5,"method":"resources/read","params":{"uri":"openmv://frame/latest"}}"#;
        let reply = crate::mcp::handle_mcp_jsonrpc(req, &shared, &tx).unwrap();
        assert_eq!(
            reply["result"]["contents"][0]["blob"],
            crate::util::base64_encode(&jpg())
        );
        {
            let mut st = shared.write().unwrap();
            assert!(!st.connected);
            assert_eq!(st.frame_history.len(), 2);
            assert_eq!(st.external_source, Some("mjpeg"));
            st.usb_takeover();
            assert!(
                st.frame.is_none() && st.frame_history.is_empty() && st.external_source.is_none()
            );
        }
        assert!(publish(&shared, decode(jpg()).unwrap(), true, true).is_err());
    }

    #[test]
    fn split_markers_and_bad_urls() {
        struct ByteReader(Cursor<Vec<u8>>);
        impl Read for ByteReader {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                self.0.read(&mut out[..1])
            }
        }
        let bytes = [HEAD, &jpg()].concat();
        let mut got = false;
        read_stream(ByteReader(Cursor::new(bytes)), &mut |f| {
            got = f.width == 2;
            false
        })
        .unwrap();
        assert!(got);
        assert!(endpoint("http://127.0.0.1:80/x\r\nExtra").is_err());
        assert!(read_stream(&b"HTTP/1.0 404 Bad\r\n\r\n"[..], &mut |_| panic!()).is_err());
        assert!(decode(vec![0, 1, 2]).is_err());
    }

    #[test]
    fn png_batch_and_history() {
        let mut bytes = Cursor::new(vec![]);
        image::RgbImage::from_pixel(5, 3, image::Rgb([145u8, 35, 21]))
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        let shared = AppShared::default();
        for i in 0..2 {
            let frame = decode(bytes.get_ref().clone()).unwrap();
            assert_eq!(&frame.rgb[..3], &[145, 35, 21]);
            publish(&shared, frame, i == 0, true).unwrap();
        }
        let capture = serde_json::json!({"action":"capture","scene":"MaixCam","role":"target","roi":{"x":0,"y":0,"w":5,"h":3}});
        crate::lighting::run(&shared, &capture).unwrap();
        let result =
            crate::lighting::run(&shared, &serde_json::json!({"action":"optimize"})).unwrap();
        assert!(result["maixpy"]
            .as_str()
            .unwrap()
            .contains("img.find_blobs"));
        assert_eq!(shared.read().unwrap().frame_history.len(), 2);
    }
}
