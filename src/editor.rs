use eframe::egui;
use egui::text::{LayoutJob, TextFormat};

pub const DEFAULT_OPENMV_SCRIPT: &str = r#"# OpenMV Lite 示例脚本 (兼容 v5.0+ / v4.x)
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

    let fmt_default = TextFormat::simple(font_id.clone(), egui::Color32::from_rgb(224, 232, 245));
    let fmt_kw = TextFormat::simple(font_id.clone(), egui::Color32::from_rgb(198, 130, 255));
    let fmt_builtin = TextFormat::simple(font_id.clone(), egui::Color32::from_rgb(95, 195, 255));
    let fmt_str = TextFormat::simple(font_id.clone(), egui::Color32::from_rgb(135, 225, 145));
    let fmt_num = TextFormat::simple(font_id.clone(), egui::Color32::from_rgb(255, 195, 105));
    let fmt_comment = TextFormat::simple(font_id.clone(), egui::Color32::from_rgb(115, 130, 150));
    let fmt_punct = TextFormat::simple(font_id, egui::Color32::from_rgb(165, 180, 200));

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

                let mut layouter = |ui: &egui::Ui, string: &str, wrap_width: f32| {
                    let mut job = highlight_python(string, font_size);
                    job.wrap.max_width = wrap_width;
                    ui.fonts(|f| f.layout_job(job))
                };

                let avail_w = ui.available_width().max(260.0);
                let resp = ui.add(
                    egui::TextEdit::multiline(code)
                        .id_source("builtin_py_textedit")
                        .code_editor()
                        .desired_width(avail_w)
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
