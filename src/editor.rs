use eframe::egui;
use egui::text::{LayoutJob, TextFormat};

pub const DEFAULT_OPENMV_SCRIPT: &str = r#"# VisionLink 示例脚本 (兼容 v5.0+ / v4.x)
import time
try:
    import csi
    cam = csi.CSI()
    cam.reset()
    cam.pixformat(csi.RGB565)
    cam.framesize(csi.QVGA)
    snap = cam.snapshot
except ImportError:
    import sensor
    sensor.reset()
    sensor.set_pixformat(sensor.RGB565)
    sensor.set_framesize(sensor.QVGA)
    sensor.skip_frames(time=1000)
    snap = sensor.snapshot

clock = time.clock()
while True:
    clock.tick()
    img = snap()
    print("FPS:", round(clock.fps(), 1))
"#;

pub const TEMPLATE_BLOB_UART: &str = r#"# 色块追踪 + UART 串口封包 (兼容 v5.0+ / v4.x)
import time, ustruct
from machine import UART

try:
    import csi
    cam = csi.CSI()
    cam.reset()
    cam.pixformat(csi.RGB565)
    cam.framesize(csi.QVGA)
    snap = cam.snapshot
except ImportError:
    import sensor
    sensor.reset()
    sensor.set_pixformat(sensor.RGB565)
    sensor.set_framesize(sensor.QVGA)
    sensor.set_auto_gain(False)
    sensor.set_auto_whitebal(False)
    sensor.skip_frames(time=1000)
    snap = sensor.snapshot

thresholds = [(30, 80, 20, 80, 10, 70)]
uart = UART(3, 115200)
clock = time.clock()

while True:
    clock.tick()
    img = snap()
    blobs = img.find_blobs(thresholds, pixels_threshold=80, area_threshold=80, merge=True)
    if blobs:
        b = max(blobs, key=lambda x: x.pixels())
        img.draw_rectangle(b.rect(), color=(0, 255, 0))
        img.draw_cross(b.cx(), b.cy(), color=(255, 0, 0))
        err_x = b.cx() - img.width() // 2
        err_y = b.cy() - img.height() // 2
        uart.write(ustruct.pack("<BBhhB", 0xAA, 0x55, err_x, err_y, 0x0D))
        print("err_x:", err_x, "err_y:", err_y, "fps:", round(clock.fps(), 1))
"#;

pub const TEMPLATE_APRILTAG: &str = r#"# AprilTag 识别与位姿测距 (TAG36H11)
import time, math

try:
    import csi
    cam = csi.CSI()
    cam.reset()
    cam.pixformat(csi.RGB565)
    cam.framesize(csi.QQVGA)
    snap = cam.snapshot
except ImportError:
    import sensor
    sensor.reset()
    sensor.set_pixformat(sensor.RGB565)
    sensor.set_framesize(sensor.QQVGA)
    sensor.skip_frames(time=1000)
    snap = sensor.snapshot

clock = time.clock()
while True:
    clock.tick()
    img = snap()
    for tag in img.find_apriltags():
        img.draw_rectangle(tag.rect(), color=(255, 220, 0))
        img.draw_cross(tag.cx(), tag.cy(), color=(0, 255, 0))
        deg = round(math.degrees(tag.z_rotation()), 1)
        print("id:", tag.id(), "cx:", tag.cx(), "cy:", tag.cy(), "deg:", deg)
"#;

pub const TEMPLATE_LINE_FOLLOW: &str = r#"# 黑线巡线线性回归 (Robust Line Following)
import time

try:
    import csi
    cam = csi.CSI()
    cam.reset()
    cam.pixformat(csi.GRAYSCALE)
    cam.framesize(csi.QQVGA)
    snap = cam.snapshot
except ImportError:
    import sensor
    sensor.reset()
    sensor.set_pixformat(sensor.GRAYSCALE)
    sensor.set_framesize(sensor.QQVGA)
    sensor.skip_frames(time=1000)
    snap = sensor.snapshot

thresholds = [(0, 65)]
clock = time.clock()

while True:
    clock.tick()
    img = snap()
    line = img.get_regression(thresholds, robust=True)
    if line and line.magnitude() > 6:
        img.draw_line(line.line(), color=255)
        rho_err = abs(line.rho()) - img.width() / 2.0
        theta_err = line.theta() - 180 if line.theta() > 90 else line.theta()
        print("rho_err:", round(rho_err, 1), "theta_err:", theta_err, "mag:", line.magnitude())
"#;

pub const OPENMV_TEMPLATES: &[(&str, &str)] = &[
    ("基础画面预览 (v5/v4 兼容)", DEFAULT_OPENMV_SCRIPT),
    ("色块追踪 + UART 封包", TEMPLATE_BLOB_UART),
    ("AprilTag 识别与角度", TEMPLATE_APRILTAG),
    ("黑线巡线线性回归", TEMPLATE_LINE_FOLLOW),
];

/// Replace the first `thresholds = [...]` assignment in `code` with `thresholds = [<tuple>]`,
/// or prepend it near the top if none exists. Returns true if modified.
pub fn replace_or_insert_lab_threshold(code: &mut String, tuple_str: &str) -> bool {
    let replacement = format!("thresholds = [{tuple_str}]");
    let mut out = String::with_capacity(code.len() + 64);
    let mut replaced = false;
    for line in code.lines() {
        let trimmed = line.trim_start();
        if !replaced
            && (trimmed.starts_with("thresholds =")
                || trimmed.starts_with("thresholds=")
                || trimmed.starts_with("THRESHOLD =")
                || trimmed.starts_with("threshold ="))
        {
            let indent_len = line.len() - trimmed.len();
            out.push_str(&line[..indent_len]);
            out.push_str(&replacement);
            out.push('\n');
            replaced = true;
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    if !replaced {
        let mut prefixed = String::with_capacity(code.len() + replacement.len() + 4);
        prefixed.push_str(&replacement);
        prefixed.push('\n');
        prefixed.push_str(code);
        *code = prefixed;
    } else {
        *code = out;
    }
    true
}

const PY_KEYWORDS: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class",
    "continue", "def", "del", "elif", "else", "except", "finally", "for", "from", "global",
    "if", "import", "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return",
    "try", "while", "with", "yield",
];

const PY_BUILTINS: &[&str] = &[
    "print", "len", "range", "int", "float", "str", "list", "dict", "tuple", "set", "bool",
    "abs", "min", "max", "sum", "round", "open", "enumerate", "zip", "isinstance", "Exception",
    "ImportError", "sensor", "csi", "image", "time", "machine", "pyb", "os", "math", "ustruct",
];

/// Lightweight pure-Rust Python syntax highlighter for egui `TextEdit`.
pub fn highlight_python(text: &str, font_size: f32) -> LayoutJob {
    let mut job = LayoutJob::default();
    let font_id = egui::FontId::monospace(font_size);

    let fmt_default = TextFormat::simple(font_id.clone(), egui::Color32::from_rgb(220, 220, 220));
    let fmt_kw = TextFormat::simple(font_id.clone(), egui::Color32::from_rgb(197, 158, 190));
    let fmt_builtin = TextFormat::simple(font_id.clone(), egui::Color32::from_rgb(154, 193, 214));
    let fmt_str = TextFormat::simple(font_id.clone(), egui::Color32::from_rgb(178, 200, 166));
    let fmt_num = TextFormat::simple(font_id.clone(), egui::Color32::from_rgb(214, 182, 147));
    let fmt_comment = TextFormat::simple(font_id.clone(), egui::Color32::from_rgb(146, 146, 146));
    let fmt_punct = TextFormat::simple(font_id, egui::Color32::from_rgb(188, 188, 188));

    let bytes = text.as_bytes();
    let len = bytes.len();
    let mut i = 0;

    while i < len {
        let b = bytes[i];

        // Comment until end of line
        if b == b'#' {
            let start = i;
            while i < len && bytes[i] != b'\n' {
                i += 1;
            }
            job.append(&text[start..i], 0.0, fmt_comment.clone());
            continue;
        }

        // Single or double quoted string (including triple quotes)
        if b == b'"' || b == b'\'' {
            let start = i;
            let quote = b;
            let triple = i + 2 < len && bytes[i + 1] == quote && bytes[i + 2] == quote;
            i += if triple { 3 } else { 1 };
            while i < len {
                if bytes[i] == b'\\' && i + 1 < len {
                    i += 2;
                    continue;
                }
                if triple {
                    if i + 2 < len
                        && bytes[i] == quote
                        && bytes[i + 1] == quote
                        && bytes[i + 2] == quote
                    {
                        i += 3;
                        break;
                    }
                } else if bytes[i] == quote || bytes[i] == b'\n' {
                    if bytes[i] == quote {
                        i += 1;
                    }
                    break;
                }
                i += 1;
            }
            job.append(&text[start..i], 0.0, fmt_str.clone());
            continue;
        }

        // Numbers
        if b.is_ascii_digit() {
            let start = i;
            while i < len
                && (bytes[i].is_ascii_hexdigit()
                    || bytes[i] == b'.'
                    || bytes[i] == b'x'
                    || bytes[i] == b'X'
                    || bytes[i] == b'_')
            {
                i += 1;
            }
            job.append(&text[start..i], 0.0, fmt_num.clone());
            continue;
        }

        // Identifiers / keywords / builtins
        if b.is_ascii_alphabetic() || b == b'_' {
            let start = i;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let word = &text[start..i];
            let fmt = if PY_KEYWORDS.contains(&word) {
                fmt_kw.clone()
            } else if PY_BUILTINS.contains(&word) {
                fmt_builtin.clone()
            } else {
                fmt_default.clone()
            };
            job.append(word, 0.0, fmt);
            continue;
        }

        // Whitespace or UTF-8 non-ASCII characters (advance safely by char boundary)
        let ch = text[i..].chars().next().unwrap_or(' ');
        let next_i = i + ch.len_utf8();
        let fmt = if ch.is_ascii_punctuation() {
            fmt_punct.clone()
        } else {
            fmt_default.clone()
        };
        job.append(&text[i..next_i], 0.0, fmt);
        i = next_i;
    }

    job
}

/// Renders a scrollable Python code editor with line numbers and syntax highlighting.
/// Returns `true` if the code was modified this frame.
pub fn show_python_editor(ui: &mut egui::Ui, code: &mut String) -> bool {
    let font_size = 13.0_f32;
    let mut changed = false;

    egui::ScrollArea::both()
        .id_salt("builtin_code_editor_scroll")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.horizontal_top(|ui| {
                // Line numbers gutter
                let line_count = code.lines().count().max(1)
                    + usize::from(code.ends_with('\n'));
                let gutter_text: String = (1..=line_count)
                    .map(|n| format!("{n:>3}"))
                    .collect::<Vec<_>>()
                    .join("\n");

                ui.add(
                    egui::Label::new(
                        egui::RichText::new(gutter_text)
                            .monospace()
                            .size(font_size)
                            .color(egui::Color32::from_gray(105)),
                    )
                    .selectable(false),
                );

                ui.separator();

                let mut layouter = |ui: &egui::Ui, string: &str, _wrap_width: f32| {
                    let mut job = highlight_python(string, font_size);
                    job.wrap.max_width = f32::INFINITY;
                    ui.fonts(|f| f.layout_job(job))
                };

                let avail_w = ui.available_width().max(260.0);
                let resp = ui.add(
                    egui::TextEdit::multiline(code)
                        .id_source("builtin_py_textedit")
                        .code_editor()
                        .desired_width(avail_w)
                        .frame(false)
                        .desired_rows(28)
                        .lock_focus(true)
                        .layouter(&mut layouter),
                );
                if resp.changed() {
                    changed = true;
                }
            });
        });

    changed
}
