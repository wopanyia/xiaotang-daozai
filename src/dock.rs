//! 桌面 Dock：贴着屏幕底边常驻的一排启动图标。
//!
//! 为什么在本体里而不是插件：插件跑在 QuickJS 沙箱（30 ms / 4 MiB），
//! 只能往状态页、卡片里吐数据，既开不了窗口也拉不起进程，做不了「点一下打开」。
//!
//! 这一条的做法：
//! - 独立的置顶无边框视口（`show_viewport_immediate`），窗口就是那条玻璃；
//! - 鼠标离开 0.35 s 后整条滑到屏幕外，只留 6 pt 的边缘；贴边再升起；
//! - 图标走 shell 的 160 px 大图（`dock_icons`），靠近光标放大，点击 ShellExecute；
//! - 清单单独存在 `%APPDATA%\Daozai\dock.json`，和置物架的 `shelf.txt` 互不影响；
//! - 窗口用 `SetWindowRgn` 裁成圆角：合成器不支持逐像素透明时也不会露出方角。

use crate::anim::Spring;
use crate::display_layout::Display;
use eframe::egui::{self, Color32, Id, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2};
use std::path::{Path, PathBuf};

/// 收起时露在屏幕上的边缘高度（逻辑点）。
const HIDDEN_EDGE: f32 = 6.0;
/// 鼠标离开多久后收起（秒）。
const LEAVE_DELAY: f64 = 0.35;
/// 最大放大比例。
const MAG_MAX: f32 = 0.52;
/// 放大影响的半径，单位是图标步距。
const MAG_REACH: f32 = 2.2;
/// 清单上限，和置物架一屏数量对齐。
const MAX_ITEMS: usize = 24;

fn panel_color() -> Color32 {
    Color32::from_rgba_unmultiplied(22, 28, 41, 236)
}

/// Dock 自己的设置，存在 `dock.json`，不进 `Settings`，升级时少一处冲突。
#[derive(Clone, Debug, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct Prefs {
    pub enabled: bool,
    /// 图标基准边长（逻辑点）。
    pub icon: f32,
    /// 靠近光标是否放大。
    pub magnify: bool,
    /// 鼠标离开是否自动收起。
    pub autohide: bool,
    /// 水平偏移（逻辑点），用来微调左右位置。
    pub offset: f32,
    /// 第一次运行时是否已经从置物架抄过清单。
    seeded: bool,
    pub items: Vec<PathBuf>,
}

impl Default for Prefs {
    fn default() -> Self {
        Self {
            enabled: true,
            icon: 46.0,
            magnify: true,
            autohide: true,
            offset: 0.0,
            seeded: false,
            items: Vec::new(),
        }
    }
}

pub(crate) struct DockBar {
    prefs: Prefs,
    icons: crate::dock_icons::Icons,
    slide: Spring,
    revealed: bool,
    leave_at: Option<f64>,
    drag: Option<usize>,
    toast: Option<(String, f64)>,
    hwnd: Option<isize>,
    region: Option<(i32, i32)>,
    viewport: Option<egui::ViewportId>,
    last_pos: Option<Pos2>,
    time: f64,
}

impl DockBar {
    pub(crate) fn load() -> Self {
        let mut bar = Self {
            prefs: Prefs::default(),
            icons: Default::default(),
            slide: Spring::new(0.0, 260.0, 0.82),
            revealed: false,
            leave_at: None,
            drag: None,
            toast: None,
            hwnd: None,
            region: None,
            viewport: None,
            last_pos: None,
            time: 0.0,
        };
        // 测试里不碰磁盘：App::new 在几十个单测里被构造。
        if !cfg!(test) {
            bar.read();
        }
        bar
    }

    fn path() -> PathBuf {
        crate::model::config_dir().join("dock.json")
    }

    fn read(&mut self) {
        if let Ok(bytes) = std::fs::read(Self::path()) {
            if let Ok(prefs) = serde_json::from_slice::<Prefs>(&bytes) {
                self.prefs = prefs;
            }
        }
        if !self.prefs.seeded {
            self.import_from_shelf();
            self.prefs.seeded = true;
            self.save();
        }
    }

    pub(crate) fn prefs(&self) -> &Prefs {
        &self.prefs
    }

    pub(crate) fn prefs_mut(&mut self) -> &mut Prefs {
        &mut self.prefs
    }

    pub(crate) fn save(&mut self) {
        let dir = crate::model::config_dir();
        let _ = std::fs::create_dir_all(&dir);
        if let Ok(text) = serde_json::to_vec_pretty(&self.prefs) {
            let path = Self::path();
            let temp = path.with_extension("json.tmp");
            if std::fs::write(&temp, text).is_ok() && std::fs::rename(&temp, &path).is_err() {
                let _ = std::fs::remove_file(&temp);
            }
        }
    }

    /// 从置物架抄一份清单过来：第一次运行、或者用户手动点「从置物架导入」。
    pub(crate) fn import_from_shelf(&mut self) {
        let shelf = crate::model::config_dir().join("shelf.txt");
        let Ok(text) = std::fs::read_to_string(shelf) else { return };
        for line in text.lines() {
            let path = PathBuf::from(line.trim());
            if path.as_os_str().is_empty() || self.prefs.items.contains(&path) {
                continue;
            }
            if self.prefs.items.len() >= MAX_ITEMS {
                break;
            }
            self.prefs.items.push(path);
        }
    }

    pub(crate) fn clear_items(&mut self) {
        self.prefs.items.clear();
    }

    fn notify(&mut self, text: impl Into<String>) {
        self.toast = Some((text.into(), self.time));
    }

    fn remove(&mut self, index: usize) {
        if index < self.prefs.items.len() {
            let path = self.prefs.items.remove(index);
            if let Some(name) = path.file_name() {
                let name = name.to_string_lossy().to_string();
                self.notify(format!("已从 Dock 移除 {name}"));
            }
            self.save();
        }
    }

    fn add(&mut self, path: PathBuf) {
        if self.prefs.items.contains(&path) || self.prefs.items.len() >= MAX_ITEMS {
            return;
        }
        self.prefs.items.push(path);
        self.save();
    }

    /// 每帧从主循环调一次。`suppress` 用于全屏时整体收起。
    pub(crate) fn frame(&mut self, ctx: &egui::Context, displays: &[Display], display_id: &str, suppress: bool) {
        let vp = egui::ViewportId::from_hash_of("daozai-dock");
        if !self.prefs.enabled || suppress {
            if self.viewport.take().is_some() {
                ctx.send_viewport_cmd_to(vp, egui::ViewportCommand::Close);
                self.icons.clear();
                self.hwnd = None;
                self.region = None;
                self.last_pos = None;
            }
            return;
        }

        let dt = ctx.input(|i| i.stable_dt).clamp(0.001, 0.1);
        self.time += dt as f64;
        let icon = self.prefs.icon.clamp(32.0, 68.0);
        let gap = icon * 0.22;
        let pad = icon * 0.46;
        let step = icon + gap;
        let count = self.prefs.items.len() as f32;
        let sep = icon * 0.64;
        let trash_cx = pad + count * step + sep * 0.55;
        let width = (trash_cx + icon * 0.55 + pad * 0.6).max(icon * 2.4);
        let height = icon * 2.28;
        let Some(display) = crate::display_layout::selected(displays, display_id) else {
            return;
        };
        let work = display.work;

        self.viewport = Some(vp);
        let size = egui::vec2(width, height);
        let builder = egui::ViewportBuilder::default()
            .with_title("Daozai Dock")
            .with_inner_size(size)
            .with_decorations(false)
            .with_transparent(true)
            .with_resizable(false)
            .with_taskbar(false)
            .with_always_on_top()
            .with_active(false);
        ctx.show_viewport_immediate(vp, builder, |ctx, _class| {
            let ppp = ctx.pixels_per_point();
            // 子视口的坐标系由 egui 给出，别假设左上角一定是原点。
            let rect = ctx.screen_rect();
            let pointer = ctx.input(|i| i.pointer.hover_pos());
            let inside = pointer.is_some_and(|p| rect.contains(p));
            let dragging = self.drag.is_some();
            if inside || dragging {
                self.leave_at = None;
                self.revealed = true;
            } else if !self.revealed {
                // 收起状态下贴到边缘才升起，给 4 pt 的容错。
                if pointer.is_some_and(|p| p.y >= rect.top() - 4.0) {
                    self.revealed = true;
                }
            }
            if !inside && !dragging && self.prefs.autohide {
                let since = *self.leave_at.get_or_insert(self.time);
                if self.time - since > LEAVE_DELAY {
                    self.revealed = false;
                }
            }
            if !self.prefs.autohide {
                self.revealed = true;
            }
            self.slide.target = if self.revealed { 1.0 } else { 0.0 };
            self.slide.step(dt);
            if !self.slide.settled(1.0) {
                ctx.request_repaint();
            }
            let progress = self.slide.pos.clamp(0.0, 1.0);

            // 定位：展开时面板底边贴住工作区底边；收起时只把顶上 HIDDEN_EDGE 留在屏幕内。
            let work_left = work.left as f32 / ppp;
            let work_right = work.right as f32 / ppp;
            let work_bottom = work.bottom as f32 / ppp;
            let x = work_left + ((work_right - work_left) - width) * 0.5 + self.prefs.offset;
            let y = work_bottom - HIDDEN_EDGE - (height - HIDDEN_EDGE) * progress;
            let target = egui::pos2(x.round(), y.round());
            if self.last_pos.is_none_or(|last| (last - target).length() > 0.4) {
                ctx.send_viewport_cmd(egui::ViewportCommand::OuterPosition(target));
                self.last_pos = Some(target);
            }

            egui::CentralPanel::default()
                .frame(egui::Frame::new().fill(Color32::TRANSPARENT))
                .show(ctx, |ui| {
                    self.draw(ui, rect, icon, pad, step, trash_cx, pointer);
                });

            self.shape_window(ctx, width, height);
        });
    }

    /// 圆角窗口区域：合成器不支持逐像素透明时，靠它把方角裁掉。
    fn shape_window(&mut self, ctx: &egui::Context, width: f32, height: f32) {
        #[cfg(windows)]
        {
            let ppp = ctx.pixels_per_point();
            let w = (width * ppp).round() as i32;
            let h = (height * ppp).round() as i32;
            if w <= 0 || h <= 0 || self.region == Some((w, h)) {
                return;
            }
            let Some(hwnd) = self.find_window() else { return };
            let radius = (h as f32 * 0.24).round() as i32;
            unsafe {
                use windows::Win32::Graphics::Gdi::{CreateRoundRectRgn, DeleteObject, SetWindowRgn};
                let region = CreateRoundRectRgn(0, 0, w + 1, h + 1, radius * 2, radius * 2);
                if region.is_invalid() {
                    return;
                }
                if SetWindowRgn(hwnd, region, true) != 0 {
                    self.region = Some((w, h));
                } else {
                    let _ = DeleteObject(region);
                }
            }
        }
        #[cfg(not(windows))]
        let _ = (ctx, width, height);
    }

    #[cfg(windows)]
    fn find_window(&mut self) -> Option<windows::Win32::Foundation::HWND> {
        use windows::Win32::Foundation::HWND;
        if let Some(hwnd) = self.hwnd {
            return Some(HWND(hwnd as *mut core::ffi::c_void));
        }
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::UI::WindowsAndMessaging::FindWindowW;
        let mut title: Vec<u16> = std::ffi::OsStr::new("Daozai Dock").encode_wide().collect();
        title.push(0);
        let found = unsafe { FindWindowW(PCWSTR::null(), PCWSTR(title.as_ptr())) }.ok()?;
        self.hwnd = Some(found.0 as isize);
        Some(found)
    }

    fn draw(
        &mut self,
        ui: &mut egui::Ui,
        rect: Rect,
        icon: f32,
        pad: f32,
        step: f32,
        trash_cx: f32,
        pointer: Option<Pos2>,
    ) {
        let painter = ui.painter().clone();
        let radius = (rect.height() * 0.24).min(26.0);
        painter.rect_filled(rect, radius, panel_color());
        // 顶亮底暗的一层，代替真玻璃。
        let top = Rect::from_min_max(rect.min + egui::vec2(1.0, 1.0), egui::pos2(rect.right() - 1.0, rect.center().y));
        painter.rect_filled(
            top,
            egui::CornerRadius { nw: radius as u8, ne: radius as u8, sw: 0, se: 0 },
            Color32::from_white_alpha(16),
        );
        painter.rect_stroke(
            rect.shrink(0.5),
            radius,
            Stroke::new(1.0, Color32::from_white_alpha(34)),
            StrokeKind::Inside,
        );

        let bottom = rect.bottom() - icon * 0.30;
        let items = self.prefs.items.clone();
        let drag = self.drag;
        for (i, path) in items.iter().enumerate() {
            let base_cx = rect.left() + pad + icon * 0.5 + i as f32 * step;
            let scale = if self.prefs.magnify {
                match pointer {
                    Some(p) => 1.0 + MAG_MAX * bulge((p.x - base_cx).abs() / step, MAG_REACH),
                    None => 1.0,
                }
            } else {
                1.0
            };
            let size = icon * scale;
            let mut cx = base_cx;
            let mut cy = bottom - size * 0.5;
            // 拖动中的那张跟着光标走。
            if drag == Some(i) {
                if let Some(p) = pointer {
                    cx += (p.x - base_cx).clamp(-step * 3.0, step * 3.0) * 0.85;
                }
                cy -= icon * 0.12;
            }
            let box_rect = Rect::from_center_size(egui::pos2(cx, cy), Vec2::splat(size));
            let response = ui.interact(box_rect, Id::new(("dock-item", i)), Sense::click_and_drag());
            let exists = path.exists();
            let texture = self.icons.get(ui.ctx(), path).flatten();
            match &texture {
                Some(texture) => {
                    let tint = if exists { Color32::WHITE } else { Color32::from_white_alpha(90) };
                    painter.image(
                        texture.id(),
                        box_rect,
                        Rect::from_min_max(Pos2::ZERO, egui::pos2(1.0, 1.0)),
                        tint,
                    );
                    // 倒影：把图标下半截翻过来压暗，贴近玻璃栏的观感。
                    if exists && size > 20.0 {
                        let mirror = Rect::from_min_max(
                            egui::pos2(box_rect.left(), box_rect.bottom() + 1.0),
                            egui::pos2(box_rect.right(), box_rect.bottom() + icon * 0.26),
                        );
                        let mut mesh = egui::Mesh::default();
                        mesh.texture_id = texture.id();
                        mesh.add_rect_with_uv(
                            mirror,
                            Rect::from_min_max(egui::pos2(0.0, 0.94), egui::pos2(1.0, 0.66)),
                            Color32::from_white_alpha(30),
                        );
                        painter.add(egui::Shape::mesh(mesh));
                    }
                }
                None => {
                    // 取不到图标（刚拖进来、程序被删掉）时画一个首字母块。
                    let plate = color_for(path);
                    painter.rect_filled(box_rect.shrink(size * 0.06), size * 0.24, plate);
                    let letter = path
                        .file_stem()
                        .and_then(|name| name.to_string_lossy().chars().next())
                        .unwrap_or('?');
                    painter.text(
                        box_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        letter.to_uppercase().to_string(),
                        egui::FontId::proportional(size * 0.46),
                        Color32::from_white_alpha(if exists { 235 } else { 120 }),
                    );
                }
            }

            if response.clicked() && self.drag.is_none() {
                if exists {
                    if let Err(error) = open_path(path) {
                        self.notify(error);
                    }
                } else {
                    self.notify("文件已移动或删除，右键可以从 Dock 移除");
                }
            }
            if response.secondary_clicked() {
                self.remove(i);
                break;
            }
            if response.drag_started() {
                self.drag = Some(i);
            }
            if response.drag_stopped() {
                if let Some(from) = self.drag.take() {
                    let over_trash = pointer.is_some_and(|p| {
                        Rect::from_center_size(
                            egui::pos2(rect.left() + trash_cx, bottom - icon * 0.5),
                            Vec2::splat(icon * 1.25),
                        )
                        .contains(p)
                    });
                    if over_trash {
                        self.remove(from);
                    } else if let Some(p) = pointer {
                        let mut to = ((p.x - rect.left() - pad) / step).round().max(0.0) as usize;
                        to = to.min(self.prefs.items.len().saturating_sub(1));
                        if to != from && from < self.prefs.items.len() {
                            let item = self.prefs.items.remove(from);
                            self.prefs.items.insert(to.min(self.prefs.items.len()), item);
                            self.save();
                        }
                    }
                }
            }
        }

        // 分隔线 + 回收站
        let sep_x = rect.left() + trash_cx - icon * 0.34;
        painter.line_segment(
            [
                egui::pos2(sep_x, rect.top() + rect.height() * 0.28),
                egui::pos2(sep_x, rect.bottom() - rect.height() * 0.28),
            ],
            Stroke::new(1.0, Color32::from_white_alpha(40)),
        );
        let trash_rect = Rect::from_center_size(
            egui::pos2(rect.left() + trash_cx, bottom - icon * 0.5),
            Vec2::splat(icon),
        );
        let hot = pointer.is_some_and(|p| trash_rect.expand(icon * 0.2).contains(p));
        let ink = if self.drag.is_some() && hot {
            Color32::from_rgb(255, 110, 110)
        } else if hot {
            Color32::WHITE
        } else {
            Color32::from_white_alpha(120)
        };
        paint_trash(&painter, trash_rect, ink);
        let trash = ui.interact(trash_rect, Id::new("dock-trash"), Sense::click());
        if trash.clicked() {
            if let Err(error) = open_path(Path::new("shell:RecycleBinFolder")) {
                self.notify(error);
            }
        }

        // 拖文件进来就收进 Dock。
        let dropped: Vec<PathBuf> = ui.ctx().input(|i| {
            i.raw.dropped_files.iter().filter_map(|file| file.path.clone()).collect()
        });
        for path in dropped {
            self.add(path);
        }

        // 轻提示
        if let Some((text, at)) = self.toast.clone() {
            if self.time - at > 2.4 {
                self.toast = None;
            } else {
                let galley = painter.layout_no_wrap(text, egui::FontId::proportional(12.5), Color32::WHITE);
                let box_rect =
                    Rect::from_center_size(rect.center(), galley.size() + egui::vec2(22.0, 12.0));
                painter.rect_filled(box_rect, 8.0, Color32::from_rgba_unmultiplied(8, 10, 14, 232));
                painter.galley(box_rect.center() - galley.size() * 0.5, galley, Color32::WHITE);
                ui.ctx().request_repaint();
            }
        }
    }
}

/// 0 → 1 的钟形，边缘平滑，叠在相邻图标上不会跳。
fn bulge(distance: f32, reach: f32) -> f32 {
    if !distance.is_finite() || distance >= reach {
        0.0
    } else {
        let t = 1.0 - distance / reach;
        t * t * (3.0 - 2.0 * t)
    }
}

fn color_for(path: &Path) -> Color32 {
    let mut hash = 0u32;
    for byte in path.to_string_lossy().bytes() {
        hash = hash.wrapping_mul(31).wrapping_add(byte as u32);
    }
    const PALETTE: [Color32; 5] = [
        Color32::from_rgb(58, 122, 190),
        Color32::from_rgb(52, 148, 128),
        Color32::from_rgb(150, 104, 188),
        Color32::from_rgb(190, 122, 74),
        Color32::from_rgb(176, 78, 108),
    ];
    PALETTE[(hash % 5) as usize]
}

fn paint_trash(painter: &egui::Painter, rect: Rect, ink: Color32) {
    let w = rect.width() * 0.52;
    let h = rect.height() * 0.56;
    let cx = rect.center().x;
    let cy = rect.center().y + rect.height() * 0.06;
    let body = Rect::from_center_size(egui::pos2(cx, cy), egui::vec2(w, h));
    let stroke = Stroke::new(2.0, ink);
    painter.rect_stroke(body, 3.0, stroke, StrokeKind::Inside);
    let lid = Rect::from_min_max(
        egui::pos2(body.left() - w * 0.10, body.top() - rect.height() * 0.10),
        egui::pos2(body.right() + w * 0.10, body.top() - rect.height() * 0.045),
    );
    painter.rect_filled(lid, 1.5, ink);
    let handle = Rect::from_min_max(
        egui::pos2(cx - w * 0.18, lid.top() - rect.height() * 0.05),
        egui::pos2(cx + w * 0.18, lid.top()),
    );
    painter.rect_stroke(handle, 1.5, stroke, StrokeKind::Inside);
    for offset in [-0.22_f32, 0.0, 0.22] {
        let x = cx + w * offset;
        painter.line_segment(
            [
                egui::pos2(x, body.top() + h * 0.18),
                egui::pos2(x, body.bottom() - h * 0.12),
            ],
            Stroke::new(1.6, ink),
        );
    }
}

#[cfg(windows)]
fn open_path(path: &Path) -> Result<(), String> {
    use std::os::windows::ffi::OsStrExt;
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::{SHELLEXECUTEINFOW, ShellExecuteExW, SEE_MASK_FLAG_NO_UI};
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_FLAG_NO_UI,
        lpVerb: windows::core::w!("open"),
        lpFile: PCWSTR(wide.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }.map_err(|_| "打不开，请检查文件位置和默认应用".to_string())
}

#[cfg(not(windows))]
fn open_path(_path: &Path) -> Result<(), String> {
    Ok(())
}
