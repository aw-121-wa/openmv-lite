//! SSH client session. No secrets are stored by Lite. OpenSSH owns authentication.
use crate::{
    state::AppShared,
    util::{base64_decode, base64_encode},
};
use eframe::egui;
use serde_json::{json, Value};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::Ipv4Addr,
    process::{Command, Stdio},
    sync::mpsc::{self, Receiver, SyncSender},
    time::{Duration, Instant},
};

pub const LIVE: &str = include_str!("../examples/maixcam_live.py");
const SESSION: &str = include_str!("maix_session.py");

#[derive(Default)]
pub struct Device {
    pub host: Option<String>,
    pub running: bool,
    pub control: Option<SyncSender<Value>>,
}

pub fn tool(shared: &AppShared, args: &Value) -> Result<Value, String> {
    let st = shared.read().map_err(|_| "state unavailable")?;
    let dev = &st.maix;
    if args["action"] == "status" {
        return Ok(
            json!({"host":dev.host,"running":dev.running,"control_enabled":dev.control.is_some()}),
        );
    }
    if st.connected || st.dfu_busy {
        return Err("USB occupied".into());
    }
    let sender = dev
        .control
        .as_ref()
        .ok_or("请先在 MaixCam 面板连接并授权 MCP")?;
    let req = match args["action"].as_str() {
        Some("preview") => json!({"action":"run","script":LIVE}),
        Some("run") => {
            let s = args["script"].as_str().ok_or("missing script")?;
            if s.trim().is_empty() || s.len() > 262144 {
                return Err("script must be 1–262144 bytes".into());
            }
            json!({"action":"run","script":s})
        }
        Some("stop") => json!({"action":"stop"}),
        _ => return Err("invalid action".into()),
    };
    sender
        .try_send(req)
        .map_err(|_| "MaixCam unavailable or busy")?;
    Ok(json!({"queued":true,"host":dev.host}))
}

fn launch(ip: Ipv4Addr, user: &str) -> Result<std::process::Child, String> {
    if user.is_empty() || !user.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return Err("SSH 用户名无效".into());
    }
    let program = base64_encode(SESSION.as_bytes());
    #[cfg(windows)]
    let mut cmd = Command::new(
        std::path::PathBuf::from(std::env::var_os("SystemRoot").ok_or("SystemRoot unavailable")?)
            .join(r"System32\OpenSSH\ssh.exe"),
    );
    #[cfg(not(windows))]
    let mut cmd = Command::new("ssh");
    cmd.args([
        "-T",
        "-o",
        "ConnectTimeout=8",
        "-o",
        "ServerAliveInterval=5",
        "-o",
        "ServerAliveCountMax=2",
        "-o",
        "ClearAllForwardings=yes",
        "-o",
        "ForwardAgent=no",
        "-o",
        "StrictHostKeyChecking=ask",
        "-l",
        user,
    ])
    .arg(ip.to_string())
    .arg(format!(
        "python3 -u -c \"import base64;exec(base64.b64decode('{program}'))\""
    ))
    .stdin(Stdio::piped())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Interactive login may need the Windows OpenSSH console for host trust and password.
        cmd.creation_flags(0x00000010);
    }
    cmd.spawn()
        .map_err(|e| format!("启动系统 OpenSSH 失败: {e}"))
}

enum Event {
    Line(String),
    Data(Value),
    Frame(crate::state::FrameData),
}
fn read_output(pipe: impl Read, events: SyncSender<Event>, protocol: bool, ctx: egui::Context) {
    let mut reader = BufReader::new(pipe);
    loop {
        let mut bytes = Vec::new();
        match reader
            .by_ref()
            .take(4 * 1024 * 1024)
            .read_until(b'\n', &mut bytes)
        {
            Ok(0) | Err(_) => break,
            _ => {}
        }
        let text = String::from_utf8_lossy(&bytes);
        let line = text.trim_end();
        if line.is_empty() {
            continue;
        }
        let event = if let Some(payload) = line.strip_prefix("@lite:image ").filter(|_| protocol) {
            match base64_decode(payload).and_then(crate::inputs::decode) {
                Ok(f) => {
                    if events.try_send(Event::Frame(f)).is_ok() {
                        ctx.request_repaint()
                    }
                    continue;
                }
                Err(e) => Event::Line(format!("预览解码失败: {e}")),
            }
        } else if let Some(payload) = line.strip_prefix("@lite:event ").filter(|_| protocol) {
            match serde_json::from_str(payload) {
                Ok(v) => Event::Data(v),
                Err(_) => Event::Line("会话消息不完整".into()),
            }
        } else {
            Event::Line(line.chars().take(4096).collect())
        };
        if events.send(event).is_err() {
            break;
        }
        ctx.request_repaint();
    }
}

fn discover() -> Vec<String> {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // USB NIC DHCP peers only. Do not scan the LAN or attempt authentication.
        let script = r#"Get-CimInstance Win32_NetworkAdapterConfiguration -Filter 'IPEnabled=True' | Where-Object { $_.Description -match 'RNDIS|Remote NDIS|USB Ethernet|USB NCM|Maix|Sipeed' } | ForEach-Object { $_.DHCPServer; $_.DefaultIPGateway }"#;
        if let Ok(out) = Command::new("powershell.exe")
            .creation_flags(0x08000000)
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .output()
        {
            let mut ips: Vec<_> = String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter_map(|s| s.trim().parse::<Ipv4Addr>().ok())
                .filter(|ip| ip.is_private() || ip.is_link_local())
                .map(|ip| ip.to_string())
                .collect();
            ips.sort();
            ips.dedup();
            return ips;
        }
    }
    vec![]
}

struct Session {
    child: Option<std::process::Child>,
    tx: SyncSender<Value>,
    rx: Receiver<Event>,
    host: String,
    ready: bool,
    first: bool,
    last: Instant,
}
impl Drop for Session {
    fn drop(&mut self) {
        // Give the remote supervisor time to reap its own script before closing SSH.
        let Some(mut child) = self.child.take() else {
            return;
        };
        if self.ready {
            let _ = self.tx.try_send(json!({"action":"close"}));
        }
        std::thread::spawn(move || {
            for _ in 0..35 {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            let _ = child.kill();
            let _ = child.wait();
        });
    }
}

impl Session {
    fn new(host: &str, user: &str, ctx: &egui::Context) -> Result<Self, String> {
        let ip = host.trim().parse().map_err(|_| "请填写设备 IPv4 地址")?;
        let mut child = launch(ip, user)?;
        let mut stdin = child.stdin.take().unwrap();
        let out = child.stdout.take().unwrap();
        let err = child.stderr.take().unwrap();
        let (ev, rx) = mpsc::sync_channel(12);
        let (tx, cmd) = mpsc::sync_channel::<Value>(8);
        let (other, c1, c2) = (ev.clone(), ctx.clone(), ctx.clone());
        std::thread::spawn(move || read_output(out, ev, true, c1));
        std::thread::spawn(move || read_output(err, other, false, c2));
        std::thread::spawn(move || {
            for req in cmd {
                if req["action"] == "close" || writeln!(stdin, "{req}").is_err() {
                    break;
                }
            }
        });
        Ok(Self {
            child: Some(child),
            tx,
            rx,
            host: ip.to_string(),
            ready: false,
            first: true,
            last: Instant::now(),
        })
    }
}

pub struct Panel {
    pub open: bool,
    ip: String,
    user: String,
    session: Option<Session>,
    msg: String,
    allow: bool,
    pause_desktop: bool,
    discovery: Option<std::thread::JoinHandle<Vec<String>>>,
    addresses: Vec<String>,
    name: String,
    files: Vec<String>,
    loaded: Option<String>,
}
impl Default for Panel {
    fn default() -> Self {
        Self {
            open: false,
            ip: String::new(),
            user: "root".into(),
            session: None,
            msg: String::new(),
            allow: false,
            pause_desktop: false,
            discovery: None,
            addresses: vec![],
            name: "demo.py".into(),
            files: vec![],
            loaded: None,
        }
    }
}

impl Panel {
    pub fn active(&self) -> bool {
        self.session.is_some()
    }
    pub fn ready(&self) -> bool {
        self.session.as_ref().is_some_and(|s| s.ready)
    }
    pub fn send(&mut self, mut req: Value) {
        if req["action"] == "run" {
            req["pause_desktop"] = json!(
                self.pause_desktop && req["script"].as_str().is_some_and(|s| s.contains("camera"))
            );
        }
        if req
            .get("script")
            .and_then(Value::as_str)
            .is_some_and(|s| s.trim().is_empty() || s.len() > 262144)
        {
            self.msg = "脚本为空或超过 256 KiB".into();
            return;
        }
        if let Some(s) = &mut self.session {
            if s.tx.try_send(req).is_err() {
                self.msg = "设备忙，请稍后再试".into()
            }
        }
    }
    fn disconnect(&mut self, shared: &AppShared) {
        if let Ok(mut st) = shared.write() {
            st.maix = Default::default();
        }
        self.allow = false;
        self.pause_desktop = false;
        self.session = None;
        self.files.clear();
        self.loaded = None;
    }

    pub fn tick(&mut self, ctx: &egui::Context, shared: &AppShared) -> bool {
        let mut changed = false;
        let mut close = false;
        if let Some(s) = &mut self.session {
            ctx.request_repaint_after(Duration::from_millis(50));
            if !s.ready && s.last.elapsed() > Duration::from_secs(90) {
                close = true;
                self.msg = "SSH 登录超时，请检查认证和设备 IP".into();
            }
            if shared.read().map_or(true, |st| st.connected || st.dfu_busy) {
                close = true;
                self.msg = "OpenMV 已接管".into()
            }
            for _ in 0..24 {
                match s.rx.try_recv() {
                    Ok(Event::Line(line)) => {
                        if !s.ready {
                            self.msg = line.clone()
                        }
                        if let Ok(mut st) = shared.write() {
                            st.append_device_log(&line);
                            st.append_device_log("\n");
                        }
                    }
                    Ok(Event::Frame(f)) if s.ready && !close => {
                        if crate::inputs::publish(shared, f, s.first, false).is_ok() {
                            changed |= s.first;
                            s.first = false;
                            if let Ok(mut st) = shared.write() {
                                st.external_source = Some("maixcam");
                            }
                        }
                    }
                    Ok(Event::Frame(_)) => {}
                    Ok(Event::Data(v)) => {
                        if v["started"] == true {
                            s.first = true;
                        }
                        if v["ready"] == true {
                            s.ready = true;
                            self.msg = format!("MaixPy 已连接 · {}", s.host);
                            if let Ok(mut st) = shared.write() {
                                st.maix.host = Some(s.host.clone());
                            }
                        }
                        if let Some(running) = v["running"].as_bool() {
                            if let Ok(mut st) = shared.write() {
                                st.maix.running = running;
                            }
                        }
                        if let Some(files) = v["files"].as_array() {
                            self.files = files
                                .iter()
                                .filter_map(|x| x.as_str().map(String::from))
                                .collect();
                        }
                        if let Some(text) = v["script"].as_str() {
                            self.loaded = Some(text.into());
                        }
                        if let Some(name) = v["saved"].as_str() {
                            self.msg = format!("已保存 {name}")
                        }
                        if v["desktop_restored"] == true {
                            self.msg = "已恢复 MaixCam 桌面".into();
                        }
                        if v["auto_start"] == true {
                            self.msg =
                                "桌面服务已恢复，设备启动了自启应用。请在板上退出应用以返回桌面。"
                                    .into();
                        }
                        if let Some(err) = v["error"].as_str() {
                            self.msg = err.into();
                        }
                    }
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => {
                        close = true;
                        self.msg = format!("SSH 已断开 · {}", self.msg);
                        break;
                    }
                }
            }
            if s.ready && s.last.elapsed() > Duration::from_secs(1) {
                let _ = s.tx.try_send(json!({"action":"status"}));
                s.last = Instant::now();
            }
        }
        if close {
            self.disconnect(shared)
        }
        changed
    }

    pub fn window(
        &mut self,
        ctx: &egui::Context,
        shared: &AppShared,
        code: &str,
    ) -> Option<String> {
        if !self.open {
            return None;
        }
        let mut open = true;
        let mut editor = None;
        let (blocked, running) = shared
            .read()
            .map(|st| (st.connected || st.dfu_busy, st.maix.running))
            .unwrap_or((true, false));
        egui::Window::new("MaixCam · USB 网卡 / Wi-Fi")
            .open(&mut open)
            .default_width(400.)
            .show(ctx, |ui| {
                if blocked {
                    ui.label("请先断开 OpenMV。");
                }
                if self.session.is_none() {
                    ui.label("在设备设置 → 设备信息中查看 IP。请核对 SSH 指纹后登录。");
                    ui.horizontal(|ui| {
                        ui.label("IPv4");
                        ui.add(egui::TextEdit::singleline(&mut self.ip).desired_width(138.));
                        ui.label("用户");
                        ui.add(egui::TextEdit::singleline(&mut self.user).desired_width(72.));
                        if ui
                            .add_enabled(!blocked, egui::Button::new("连接 SSH"))
                            .clicked()
                        {
                            match Session::new(&self.ip, &self.user, ctx) {
                                Ok(s) => {
                                    self.session = Some(s);
                                    self.msg = "等待系统 SSH 登录…".into()
                                }
                                Err(e) => self.msg = e,
                            }
                        }
                    });
                    if cfg!(windows)
                        && ui.button("查找 USB 网卡候选地址").clicked()
                        && self.discovery.is_none()
                    {
                        self.discovery = Some(std::thread::spawn(discover));
                    }
                    if self.discovery.as_ref().is_some_and(|j| j.is_finished()) {
                        self.addresses = self.discovery.take().unwrap().join().unwrap_or_default();
                        self.msg = "请选择与设备信息相符的地址，或手动填写".into();
                    }
                    if self.discovery.is_some() {
                        ui.spinner();
                    }
                    for address in &self.addresses {
                        if ui.button(address).clicked() {
                            self.ip = address.clone();
                        }
                    }
                } else {
                    ui.horizontal(|ui| {
                        if ui.button("断开 SSH").clicked() {
                            self.disconnect(shared);
                            self.msg = "已断开".into();
                        }
                        if self.ready() {
                            ui.label(if running { "脚本运行中" } else { "就绪" });
                        }
                    });
                    if self.ready() {
                        ui.checkbox(
                            &mut self.pause_desktop,
                            "运行时临时退出桌面，结束后恢复桌面服务（可能启动自启应用）",
                        );
                        if ui.button("启动相机预览 · 替换本会话脚本").clicked() {
                            self.send(json!({"action":"run","script":LIVE}));
                        }
                        ui.label(
                            "编辑器模板中选择 MaixCam。自定义脚本在循环里调用 lite_preview(img)。",
                        );
                        if ui
                            .checkbox(
                                &mut self.allow,
                                "允许本机 MCP 运行和停止板端 Python（仅本次连接）",
                            )
                            .changed()
                        {
                            if let Ok(mut st) = shared.write() {
                                st.maix.control = if self.allow {
                                    self.session.as_ref().map(|s| s.tx.clone())
                                } else {
                                    None
                                };
                            }
                        }
                        ui.collapsing("板端脚本 · ~/openmv-lite", |ui| {
                            ui.horizontal(|ui| {
                                ui.add(
                                    egui::TextEdit::singleline(&mut self.name).desired_width(132.),
                                );
                                if ui.button("另存编辑器脚本").clicked() {
                                    self.send(
                                        json!({"action":"save","name":self.name,"script":code}),
                                    );
                                }
                                if ui.button("刷新列表").clicked() {
                                    self.send(json!({"action":"list"}));
                                }
                            });
                            for name in self.files.clone() {
                                if ui.button(&name).clicked() {
                                    self.send(json!({"action":"load","name":name}));
                                }
                            }
                            if self.loaded.is_some()
                                && ui.button("用读取结果替换编辑器内容").clicked()
                            {
                                editor = self.loaded.take();
                            }
                        });
                    }
                }
                ui.label(&self.msg);
            });
        self.open = open;
        editor
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mcp_requires_explicit_session_grant() {
        let shared = AppShared::default();
        let preview = json!({"action":"preview"});
        assert!(tool(&shared, &preview).is_err());
        let (tx, rx) = mpsc::sync_channel(2);
        {
            let mut st = shared.write().unwrap();
            st.maix.host = Some("192.0.2.1".into());
            st.maix.control = Some(tx);
        }
        assert!(tool(&shared, &json!({"action":"run","script":""})).is_err());
        assert!(tool(&shared, &preview).is_ok());
        assert_eq!(rx.recv().unwrap()["script"], LIVE);
        shared.write().unwrap().maix = Device::default();
        assert!(tool(&shared, &preview).is_err());
    }
    #[test]
    fn preview_logs_and_control() {
        let jpeg = crate::vision::encode_rgb_to_jpeg(&[100, 150, 200], 1, 1, 90).unwrap();
        let input = format!(
            "@lite:event {{\"ready\":true}}\n测试 42\n@lite:image {}\n",
            base64_encode(&jpeg)
        );
        let (tx, rx) = mpsc::sync_channel(4);
        read_output(input.as_bytes(), tx, true, egui::Context::default());
        assert!(matches!(rx.recv(),Ok(Event::Data(v)) if v["ready"]==true));
        assert!(matches!(rx.recv(),Ok(Event::Line(s)) if s=="测试 42"));
        assert!(matches!(rx.recv(),Ok(Event::Frame(f)) if f.jpeg==Some(jpeg)));
    }
    #[test]
    fn rejects_non_device_inputs_before_launch() {
        assert!(Session::new("bad-host", "root", &egui::Context::default()).is_err());
        assert!(launch(Ipv4Addr::LOCALHOST, "-oBadOption").is_err());
    }
}

#[test]
#[ignore = "requires a connected MaixCam and interactive OpenSSH authentication"]
fn maixcam_hardware_preview() {
    let host = std::env::var("MAIXCAM_IP").expect("set MAIXCAM_IP");
    let mut session = Session::new(&host, "root", &egui::Context::default()).unwrap();
    let mut count = 0;
    let mut deadline = Instant::now() + Duration::from_secs(120);
    let shared = AppShared::default();
    loop {
        let wait = deadline.saturating_duration_since(Instant::now());
        assert!(!wait.is_zero(), "timeout after {count} frames");
        let event = match session.rx.recv_timeout(if session.ready {
            wait.min(Duration::from_secs(3))
        } else {
            wait
        }) {
            Ok(ev) => ev,
            Err(mpsc::RecvTimeoutError::Timeout) if session.ready => {
                session.tx.send(json!({"action":"status"})).unwrap();
                continue;
            }
            Err(e) => panic!("{e}"),
        };
        match event {
            Event::Line(line) => eprintln!("{line}"),
            Event::Data(v) => {
                eprintln!("{v}");
                if v["ready"] == true {
                    session.ready = true;
                    deadline = Instant::now() + Duration::from_secs(25);
                    let script = format!("import maix\nprint('MaixPy:',maix.__file__)\n{LIVE}");
                    session
                        .tx
                        .send(json!({"action":"run","script":script,"pause_desktop":true}))
                        .unwrap();
                }
                if v["running"] == false || v.get("error").is_some() {
                    break;
                }
            }
            Event::Frame(f) => {
                if count >= 3 {
                    continue;
                }
                eprintln!("JPEG {}x{} RGB {} bytes", f.width, f.height, f.rgb.len());
                assert_eq!(f.rgb.len(), (f.width * f.height * 3) as usize);
                crate::inputs::publish(&shared, f, count == 0, false).unwrap();
                count += 1;
                if count == 3 {
                    session.tx.send(json!({"action":"stop"})).unwrap();
                }
            }
        }
    }
    assert_eq!(shared.read().unwrap().frame_history.len(), 3);
    session.tx.send(json!({"action":"close"})).unwrap();
    drop(session);
}

#[test]
#[ignore = "read-only MaixCam memory and camera diagnostics"]
fn maixcam_hardware_diagnostics() {
    let mut session = Session::new(
        &std::env::var("MAIXCAM_IP").unwrap(),
        "root",
        &egui::Context::default(),
    )
    .unwrap();
    let script = r#"
import glob,os
for line in open('/proc/meminfo'):
    if line.startswith(('MemFree:', 'MemAvailable:', 'Cma', 'MemTotal:')): print(line.strip())
for p in glob.glob('/proc/[0-9]*'):
    try:
        name=open(p+'/comm').read().strip()
        devices=set()
        for fd in glob.glob(p+'/fd/*'):
            try:
                dev=os.readlink(fd)
                if dev.startswith(('/dev/video','/dev/ion','/dev/cvi','/dev/vb','/dev/vi','/dev/vo','/dev/soph')): devices.add(dev)
            except OSError: pass
        if devices or name.startswith(('python','launcher','maix')): print(p,name,sorted(devices))
    except OSError: pass
for p in glob.glob('/proc/[0-9]*'):
    try:
        name=open(p+'/comm').read().strip()
        if name.startswith(('launcher','maixvision','python','start_maix')):
            print(p, name, open(p+'/stat').read().split()[2:4], os.readlink(p+'/exe'), open(p+'/cmdline','rb').read(70))
    except OSError: pass
for path in glob.glob('/etc/init.d/*'):
    if os.path.isfile(path) and b'launcher' in open(path,'rb').read(10000):
        print(path, [l.strip() for l in open(path,errors='ignore') if 'launcher' in l][:10])
print('DIAG_DONE')
"#;
    loop {
        match session.rx.recv_timeout(Duration::from_secs(110)).unwrap() {
            Event::Line(line) => {
                eprintln!("{line}");
                if line == "DIAG_DONE" {
                    break;
                }
            }
            Event::Data(v) if v["ready"] == true => {
                session.ready = true;
                session
                    .tx
                    .send(json!({"action":"run","script":script}))
                    .unwrap();
            }
            _ => {}
        }
    }
    session.tx.send(json!({"action":"close"})).unwrap();
    drop(session);
}
